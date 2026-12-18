//! Direct ALSA hardware output (`hw:`), the bit-perfect backend.
//!
//! Format negotiation (PLAN.md §3.3): try the source's native depth first,
//! then wider containers (`S24_3LE`, `S24_LE`, `S32_LE`) — never narrower.
//! Rate must match exactly; if the device cannot, opening fails with the
//! reason (the resampler that would paper over this lands in Phase 3).
//! Samples are packed with `muktosur_core::pack_i32` and written raw via
//! `io_bytes`, so no hidden ALSA conversions occur (no `plug` layer).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use muktosur_core::{pack_i32, SampleFormat, StreamInfo};

use crate::output::{Output, Result};

fn to_alsa(format: SampleFormat) -> Format {
    match format {
        SampleFormat::S16Le => Format::S16LE,
        SampleFormat::S24_3Le => Format::s24_3(),
        SampleFormat::S24Le => Format::S24LE,
        SampleFormat::S32Le => Format::S32LE,
    }
}

fn format_name(format: SampleFormat) -> &'static str {
    match format {
        SampleFormat::S16Le => "S16_LE",
        SampleFormat::S24_3Le => "S24_3LE",
        SampleFormat::S24Le => "S24_LE",
        SampleFormat::S32Le => "S32_LE",
    }
}

fn boxed(e: impl std::fmt::Display) -> Box<dyn std::error::Error + Send + Sync> {
    e.to_string().into()
}

/// One negotiation attempt on a freshly opened device. Returns the PCM
/// and the rate actually negotiated (which may differ from `sample_rate`
/// when `allow_nearest_rate` is set — the engine resamples to match).
fn try_open(
    device: &str,
    candidate: SampleFormat,
    channels: u16,
    sample_rate: u32,
    allow_nearest_rate: bool,
) -> std::result::Result<(PCM, u32), String> {
    let pcm = PCM::new(device, Direction::Playback, false).map_err(|e| e.to_string())?;
    let hw = HwParams::any(&pcm).map_err(|e| e.to_string())?;
    hw.set_access(Access::RWInterleaved)
        .map_err(|e| e.to_string())?;
    hw.set_format(to_alsa(candidate))
        .map_err(|e| e.to_string())?;
    let ch_actual = hw
        .set_channels_near(channels as u32)
        .map_err(|e| e.to_string())?;
    if ch_actual != channels as u32 {
        return Err(format!(
            "channels: device offers {ch_actual}, need {channels}"
        ));
    }
    let rate_actual = hw
        .set_rate_near(sample_rate, ValueOr::Nearest)
        .map_err(|e| e.to_string())?;
    if rate_actual != sample_rate && !allow_nearest_rate {
        return Err(format!(
            "rate: device offers {rate_actual} Hz, need exactly {sample_rate} Hz"
        ));
    }
    // ~100 ms device buffer in 25 ms periods; the engine ring provides
    // the long cushion. Non-fatal if the device prefers its own.
    let _ = hw.set_buffer_time_near(100_000, ValueOr::Nearest);
    let _ = hw.set_period_time_near(25_000, ValueOr::Nearest);
    pcm.hw_params(&hw).map_err(|e| e.to_string())?;

    // Read back what was actually accepted.
    let current = pcm.hw_params_current().map_err(|e| e.to_string())?;
    let got_format = current.get_format().map_err(|e| e.to_string())?;
    if got_format != to_alsa(candidate) {
        return Err(format!(
            "format readback {got_format:?} != requested {candidate:?}"
        ));
    }
    let got_rate = current.get_rate().map_err(|e| e.to_string())?;
    if let (Ok(buf_frames), Ok(period_frames)) =
        (current.get_buffer_size(), current.get_period_size())
    {
        if buf_frames > 1 && period_frames > 0 {
            if let Ok(sw) = pcm.sw_params_current() {
                // Cushion startup against an underrun when the first write is a
                // partial chunk smaller than one period.
                let start = period_frames.min(buf_frames / 2).max(1);
                if sw.set_start_threshold(start).is_ok() {
                    let _ = pcm.sw_params(&sw);
                }
            }
        }
    }
    drop(current);
    drop(hw);
    Ok((pcm, got_rate))
}

// --- ReserveDevice1 (org.freedesktop.ReserveDevice1.Audio<N>) ---
//
// Exclusive `hw:` access needs the sound server to release the card.
// The reservation protocol: own the bus name
// `org.freedesktop.ReserveDevice1.Audio<N>`; to take a device from the
// current holder, call RequestRelease(priority) on it — a holder with a
// lower priority releases. Dropping our connection releases the name
// so the server can reclaim the device.

const RESERVE_PRIORITY: i32 = 200;

struct ReserveInterface {
    priority: i32,
    released: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.freedesktop.ReserveDevice1")]
impl ReserveInterface {
    fn request_release(&self, priority: i32) -> bool {
        if priority > self.priority {
            self.released.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    #[zbus(property)]
    fn priority(&self) -> i32 {
        self.priority
    }

    #[zbus(property)]
    fn application_name(&self) -> String {
        "Muktosur".to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    /// Current D-Bus holder has equal or higher priority and explicitly
    /// refused `RequestRelease`.
    Refused(String),
    /// Reservation service is unavailable or timed out while waiting for a
    /// lower-priority holder to release.
    Unavailable(String),
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(msg) | Self::Unavailable(msg) => f.write_str(msg),
        }
    }
}

pub struct DeviceReservation {
    card: u32,
    // Held for its lifetime: dropping the connection releases the name.
    _conn: zbus::Connection,
    released: Arc<AtomicBool>,
}

fn is_owner_reply(reply: &zbus::fdo::RequestNameReply) -> bool {
    matches!(
        reply,
        zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner
    )
}

impl DeviceReservation {
    pub fn card_index(&self) -> u32 {
        self.card
    }

    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::SeqCst)
    }

    pub fn released_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.released)
    }

    pub fn acquire(device: &str) -> std::result::Result<Self, String> {
        Self::acquire_detailed(device).map_err(|e| e.to_string())
    }

    pub fn acquire_detailed(device: &str) -> std::result::Result<Self, AcquireError> {
        let card = card_index_from_hw(device).ok_or_else(|| {
            AcquireError::Unavailable(format!("cannot determine ALSA card index for {device}"))
        })?;
        let name = format!("org.freedesktop.ReserveDevice1.Audio{card}");
        let path = format!("/org/freedesktop/ReserveDevice1/Audio{card}");
        let released = Arc::new(AtomicBool::new(false));
        zbus::block_on(async move {
            let conn = zbus::connection::Builder::session()
                .serve_at(
                    path.as_str(),
                    ReserveInterface {
                        priority: RESERVE_PRIORITY,
                        released: released.clone(),
                    },
                )
                .build()
                .await
                .map_err(|e| AcquireError::Unavailable(e.to_string()))?;
            // Queue for the name first (no DO_NOT_QUEUE): the protocol
            // guarantees the next owner is the queued contender when
            // the holder releases, so the sound server cannot win the
            // name back in the gap between release and our next poll.
            let flags = zbus::fdo::RequestNameFlags::ALLOW_REPLACEMENT;
            // Fast path: name free? Fail fast on D-Bus errors (e.g. AccessDenied)
            // instead of polling for 8 seconds.
            match conn.request_name_with_flags(name.as_str(), flags).await {
                Ok(reply) if is_owner_reply(&reply) => {
                    return Ok(Self {
                        card,
                        _conn: conn,
                        released,
                    });
                }
                Err(e) => {
                    return Err(AcquireError::Unavailable(e.to_string()));
                }
                Ok(_) => {}
            }
            // Held by the sound server (with DO_NOT_QUEUE zbus reports
            // this as an Err rather than Ok(Exists)): ask it to release,
            // then poll for ownership. The release call runs on its own
            // thread so a slow holder cannot stall polling.
            let conn2 = conn.clone();
            let name2 = name.clone();
            let path2 = path.clone();
            let refused = Arc::new(AtomicBool::new(false));
            let refused2 = Arc::clone(&refused);
            std::thread::spawn(move || {
                zbus::block_on(async move {
                    if let Ok(reply) = conn2
                        .call_method(
                            Some(name2.as_str()),
                            path2.as_str(),
                            Some("org.freedesktop.ReserveDevice1"),
                            "RequestRelease",
                            &RESERVE_PRIORITY,
                        )
                        .await
                    {
                        if let Ok(false) = reply.body().deserialize::<bool>() {
                            refused2.store(true, Ordering::SeqCst);
                        }
                    }
                });
            });
            // WirePlumber can take a few seconds to suspend the device,
            // reroute streams and reply to RequestRelease. (When the
            // device is idle/suspended acquisition can be slower; the
            // caller then continues without the reservation and either
            // opens the free device or falls back to shared output.)
            // If the current holder explicitly refuses RequestRelease, stop
            // polling right away instead of burning the full 8 s budget.
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                if refused.load(Ordering::SeqCst) {
                    return Err(AcquireError::Refused(format!(
                        "{name} held by higher-priority application (RequestRelease refused)"
                    )));
                }
                match conn.request_name_with_flags(name.as_str(), flags).await {
                    Ok(ref reply) if is_owner_reply(reply) => {
                        return Ok(Self {
                            card,
                            _conn: conn,
                            released,
                        });
                    }
                    Ok(_) => {
                        if Instant::now() >= deadline {
                            return Err(AcquireError::Unavailable(format!(
                                "timed out waiting for {name} (held by sound server)"
                            )));
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(e) => {
                        if Instant::now() >= deadline {
                            return Err(AcquireError::Unavailable(format!(
                                "timed out waiting for {name} (held by sound server): {e}"
                            )));
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        })
    }
}

fn parse_card_index(cards_text: &str, card_id: &str) -> Option<u32> {
    for line in cards_text.lines() {
        let mut parts = line.split_whitespace();
        let Some(idx_str) = parts.next() else {
            continue;
        };
        let Ok(idx) = idx_str.parse::<u32>() else {
            continue;
        };
        if let Some(rest) = line.split('[').nth(1) {
            if let Some(id) = rest.split(']').next() {
                if id.trim() == card_id {
                    return Some(idx);
                }
            }
        }
    }
    None
}

pub fn card_index_from_hw(device: &str) -> Option<u32> {
    let caps = device.strip_prefix("hw:")?;
    let card_part = caps.split(',').next()?;
    let id = match card_part.strip_prefix("CARD=") {
        Some(id) => id,
        None => return card_part.parse::<u32>().ok(),
    };
    if let Ok(n) = id.parse::<u32>() {
        return Some(n);
    }
    let text = std::fs::read_to_string("/proc/asound/cards").ok()?;
    parse_card_index(&text, id)
}

pub struct AlsaOutput {
    device: String,
    pcm: PCM,
    format: SampleFormat,
    channels: u16,
    #[allow(dead_code)]
    sample_rate: u32,
    frames: u64,
    scratch_i16: Vec<i16>,
    scratch_i32: Vec<i32>,
    scratch_bytes: Vec<u8>,
    released_flag: Option<Arc<AtomicBool>>,
    // Declared after `pcm` so the device is closed before the
    // reservation is released (drop order = declaration order).
    _reservation: Option<DeviceReservation>,
}

impl AlsaOutput {
    /// Open `device` (e.g. `hw:CARD=DAC,DEV=0`) for `info`'s stream,
    /// acquiring an exclusive `ReserveDevice1` reservation if `hw:`.
    pub fn open(device: &str, info: StreamInfo) -> Result<Self> {
        let reservation = if device.starts_with("hw:") {
            match DeviceReservation::acquire(device) {
                Ok(r) => Some(r),
                Err(e) => {
                    eprintln!(
                        "muktosur: device reservation for {device} unavailable: {e} \
                         (continuing without)"
                    );
                    None
                }
            }
        } else {
            None
        };
        let flag = reservation.as_ref().map(|r| r.released_flag());
        Self::open_inner(device, info, reservation, flag)
    }

    /// Open `device` reusing a caller-owned `DeviceReservation` so format
    /// changes on the same card do not release and re-acquire D-Bus ownership.
    pub fn open_with_reservation(
        device: &str,
        info: StreamInfo,
        reservation: Option<&DeviceReservation>,
    ) -> Result<Self> {
        let flag = reservation.map(|r| r.released_flag());
        Self::open_inner(device, info, None, flag)
    }

    fn open_inner(
        device: &str,
        info: StreamInfo,
        reservation: Option<DeviceReservation>,
        released_flag: Option<Arc<AtomicBool>>,
    ) -> Result<Self> {
        let mut attempts: Vec<String> = Vec::new();
        // Pass 1: exact source rate. Pass 2: nearest device rate (the
        // engine resamples to it — see ResamplerWrapper in engine.rs).
        for allow_nearest_rate in [false, true] {
            for candidate in SampleFormat::candidates_for(info.bits_per_sample) {
                match try_open(
                    device,
                    *candidate,
                    info.channels,
                    info.sample_rate,
                    allow_nearest_rate,
                ) {
                    Ok((pcm, actual_rate)) => {
                        return Ok(Self {
                            device: device.to_string(),
                            pcm,
                            format: *candidate,
                            channels: info.channels,
                            sample_rate: actual_rate,
                            frames: 0,
                            scratch_i16: Vec::new(),
                            scratch_i32: Vec::new(),
                            scratch_bytes: Vec::new(),
                            released_flag,
                            _reservation: reservation,
                        });
                    }
                    Err(e) => {
                        if e.to_lowercase().contains("busy") {
                            return Err(boxed(format!(
                                "open {device}: {e}. The device is held by another \
                             application or the sound server; exclusive mode \
                             needs the ReserveDevice1 reservation (Phase 5)"
                            )));
                        }
                        attempts.push(format!("{}: {e}", format_name(*candidate)));
                    }
                }
            }
        }
        Err(boxed(format!(
            "no ALSA format/rate combination on {device} accepts \
             {} Hz / {}-bit / {} ch [{}]",
            info.sample_rate,
            info.bits_per_sample,
            info.channels,
            attempts.join("; ")
        )))
    }

    /// Human-readable negotiated signal path, for the status bar/logs.
    pub fn negotiated_description(&self) -> String {
        format!(
            "{} {} Hz / {}-bit / {} ch",
            self.device,
            self.sample_rate,
            self.format.bits(),
            self.channels
        )
    }

    pub fn format(&self) -> SampleFormat {
        self.format
    }

    fn released(&self) -> bool {
        self.released_flag
            .as_ref()
            .is_some_and(|f| f.load(Ordering::SeqCst))
    }
}

/// Write all of `buf` through `io`, handling partial writes (`writei`
/// returns *frames* written, so advance by frames × elems_per_frame)
/// and recovering from xruns a bounded number of times.
/// Write all frames, returning `(frames_actually_written, result)` so the
/// caller can account for a partially written buffer on error (the engine
/// retries only the unwritten tail on a reopened output).
fn write_all<T: Copy>(
    io: &alsa::pcm::IO<'_, T>,
    pcm: &PCM,
    buf: &[T],
    elems_per_frame: usize,
    device: &str,
    released: Option<&AtomicBool>,
) -> (u64, Result<()>) {
    let mut offset = 0usize;
    let mut recoveries = 0u32;
    let mut stalls = 0u32;
    while offset < buf.len() {
        if released.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return (
                (offset / elems_per_frame) as u64,
                Err(boxed(format!(
                    "ALSA device {device} released to higher-priority requester"
                ))),
            );
        }
        match io.writei(&buf[offset..]) {
            Ok(0) => {
                stalls += 1;
                if stalls > 1000 {
                    return (
                        (offset / elems_per_frame) as u64,
                        Err(boxed(format!(
                            "ALSA writei returned 0 repeatedly on {device}"
                        ))),
                    );
                }
                std::thread::yield_now();
            }
            Ok(frames_written) => {
                stalls = 0;
                offset += frames_written * elems_per_frame;
            }
            Err(e) => {
                recoveries += 1;
                if recoveries > 50 {
                    return (
                        (offset / elems_per_frame) as u64,
                        Err(boxed(format!(
                            "ALSA writei failed repeatedly on {device}: {e}"
                        ))),
                    );
                }
                if let Err(e) = pcm.try_recover(e, true) {
                    return (
                        (offset / elems_per_frame) as u64,
                        Err(boxed(format!("ALSA recover on {device}: {e}"))),
                    );
                }
            }
        }
    }
    ((offset / elems_per_frame) as u64, Ok(()))
}

impl Output for AlsaOutput {
    fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
        if self.released() {
            return Err(boxed(format!(
                "ALSA device {} released to higher-priority requester",
                self.device
            )));
        }
        if samples.is_empty() {
            return Ok(());
        }
        let channels = self.channels.max(1) as usize;
        let released = self.released_flag.as_deref();
        let (written_frames, result): (u64, Result<()>) = match self.format {
            SampleFormat::S16Le => {
                self.scratch_i16.resize(samples.len(), 0);
                for (dst, src) in self.scratch_i16.iter_mut().zip(samples.iter()) {
                    *dst = (*src >> 16) as i16;
                }
                let io = self.pcm.io_i16().map_err(boxed)?;
                write_all(
                    &io,
                    &self.pcm,
                    &self.scratch_i16,
                    channels,
                    &self.device,
                    released,
                )
            }
            SampleFormat::S24Le => {
                self.scratch_i32.resize(samples.len(), 0);
                for (dst, src) in self.scratch_i32.iter_mut().zip(samples.iter()) {
                    *dst = *src >> 8;
                }
                let io = self.pcm.io_i32_s24().map_err(boxed)?;
                write_all(
                    &io,
                    &self.pcm,
                    &self.scratch_i32,
                    channels,
                    &self.device,
                    released,
                )
            }
            SampleFormat::S32Le => {
                let io = self.pcm.io_i32().map_err(boxed)?;
                write_all(&io, &self.pcm, samples, channels, &self.device, released)
            }
            SampleFormat::S24_3Le => {
                let needed = samples.len() * self.format.bytes_per_sample();
                self.scratch_bytes.resize(needed, 0);
                let packed = pack_i32(samples, self.format, &mut self.scratch_bytes);
                debug_assert_eq!(packed, needed);
                let io = self.pcm.io_bytes();
                write_all(
                    &io,
                    &self.pcm,
                    &self.scratch_bytes,
                    channels * 3,
                    &self.device,
                    released,
                )
            }
        };
        // Count frames actually accepted by the device even on error, so
        // the engine can retry only the unwritten tail after a reopen.
        self.frames += written_frames;
        result?;
        Ok(())
    }

    fn frames_written(&self) -> u64 {
        self.frames
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn bits_per_sample(&self) -> u16 {
        self.format.bits()
    }

    fn is_bit_perfect(&self) -> bool {
        self.device.starts_with("hw:")
    }

    fn is_released(&self) -> bool {
        self.released()
    }

    fn backend_name(&self) -> &'static str {
        "ALSA"
    }
}

impl Drop for AlsaOutput {
    fn drop(&mut self) {
        if self.released() {
            // Higher-priority requester already received `true` from
            // RequestRelease; drop buffered playback immediately instead of
            // stalling up to ~100 ms in `pcm.drain()`.
            let _ = self.pcm.drop();
        } else {
            // Ensure very short streams (< start_threshold) still start before
            // draining their buffered tail.
            if self.frames > 0 && matches!(self.pcm.state(), alsa::pcm::State::Prepared) {
                let _ = self.pcm.start();
            }
            // Play out whatever is buffered instead of cutting the tail.
            let _ = self.pcm.drain();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_card_index_from_proc_asound_cards() {
        let text = " 0 [PCH            ]: HDA-Intel - HDA Intel PCH\n                      HDA Intel PCH at 0xd5228000 irq 135\n 1 [DAC            ]: USB-Audio - DAC\n                      CM108 at usb-1\n";
        assert_eq!(parse_card_index(text, "PCH"), Some(0));
        assert_eq!(parse_card_index(text, "DAC"), Some(1));
        assert_eq!(parse_card_index(text, "DA"), None);
        assert_eq!(parse_card_index(text, "NOPE"), None);
    }

    #[test]
    fn card_index_from_hw_device_strings() {
        assert_eq!(card_index_from_hw("hw:0"), Some(0));
        assert_eq!(card_index_from_hw("hw:2,1"), Some(2));
        assert_eq!(card_index_from_hw("default"), None);
        assert_eq!(card_index_from_hw("hw:CARD=NOPE,DEV=0"), None);
    }

    #[test]
    fn reserve_interface_accepts_strictly_higher_priority_only() {
        let released = Arc::new(AtomicBool::new(false));
        let iface = ReserveInterface {
            priority: RESERVE_PRIORITY,
            released: Arc::clone(&released),
        };
        assert!(!iface.request_release(RESERVE_PRIORITY - 1));
        assert!(!released.load(Ordering::SeqCst));
        assert!(!iface.request_release(RESERVE_PRIORITY));
        assert!(!released.load(Ordering::SeqCst));
        assert!(iface.request_release(RESERVE_PRIORITY + 1));
        assert!(released.load(Ordering::SeqCst));
    }

    #[test]
    fn owner_reply_accepts_primary_and_already_owner() {
        use zbus::fdo::RequestNameReply;
        assert!(is_owner_reply(&RequestNameReply::PrimaryOwner));
        assert!(is_owner_reply(&RequestNameReply::AlreadyOwner));
        assert!(!is_owner_reply(&RequestNameReply::InQueue));
        assert!(!is_owner_reply(&RequestNameReply::Exists));
    }
}
