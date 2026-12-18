//! Shared-mode output via the PulseAudio API (also served by
//! PipeWire's Pulse server). The server mixes/resamples internally,
//! so this path is **not bit-perfect** — it is the fallback when
//! exclusive ALSA access is unavailable or unwanted.
//!
//! Threading: a dedicated thread owns the (non-thread-safe) standard
//! mainloop + context + stream. The engine output thread hands over
//! byte chunks through a bounded channel (backpressure), and the
//! Pulse thread interleaves mainloop iteration with chunk writes
//! bounded by the stream's writable size.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use libpulse_binding::context::{FlagSet as ContextFlagSet, State as ContextState};
use libpulse_binding::mainloop::standard::Mainloop;
use libpulse_binding::sample::{Format as PulseFormat, Spec};
use libpulse_binding::stream::{SeekMode, State as StreamState};
use muktosur_core::{pack_i32, SampleFormat, StreamInfo};

use crate::output::{Output, Result};

fn boxed(e: impl std::fmt::Display) -> Box<dyn std::error::Error + Send + Sync> {
    e.to_string().into()
}

fn pulse_format(format: SampleFormat) -> PulseFormat {
    match format {
        SampleFormat::S16Le => PulseFormat::S16le,
        SampleFormat::S24_3Le => PulseFormat::S24le,
        SampleFormat::S24Le => PulseFormat::S24_32le,
        SampleFormat::S32Le => PulseFormat::S32le,
    }
}

fn core_format_for(bits: u16) -> (SampleFormat, u16) {
    match bits {
        0 => (SampleFormat::S32Le, 32),
        1..=16 => (SampleFormat::S16Le, 16),
        17..=24 => (SampleFormat::S24Le, 24),
        _ => (SampleFormat::S32Le, 32),
    }
}

pub struct PulseOutput {
    tx: Option<SyncSender<Vec<u8>>>,
    ret_rx: Receiver<Vec<u8>>,
    handle: Option<std::thread::JoinHandle<()>>,
    abort: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    channels: u16,
    sample_rate: u32,
    bits: u16,
    format: SampleFormat,
    frames: AtomicU64,
}

impl PulseOutput {
    pub fn open(info: StreamInfo) -> Result<Self> {
        let channels = info.channels.max(1);
        let (format, bits) = core_format_for(info.bits_per_sample);
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let (ret_tx, ret_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let abort = Arc::new(AtomicBool::new(false));
        let abort_worker = Arc::clone(&abort);
        let dead = Arc::new(AtomicBool::new(false));
        let dead_worker = Arc::clone(&dead);
        let (rate, pulse_fmt, sample_bytes) = (
            info.sample_rate,
            pulse_format(format),
            format.bytes_per_sample() as u32,
        );
        let handle = std::thread::spawn(move || {
            pulse_thread(
                rx,
                ret_tx,
                rate,
                channels,
                pulse_fmt,
                sample_bytes,
                ready_tx,
                abort_worker,
                dead_worker,
            );
        });
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                tx: Some(tx),
                ret_rx,
                handle: Some(handle),
                abort,
                dead,
                channels,
                sample_rate: info.sample_rate,
                bits,
                format,
                frames: AtomicU64::new(0),
            }),
            Ok(Err(e)) => Err(boxed(e)),
            Err(_) => {
                abort.store(true, Ordering::SeqCst);
                Err(boxed("timed out connecting to PulseAudio server"))
            }
        }
    }
}

impl Output for PulseOutput {
    fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        if self.dead.load(Ordering::SeqCst) {
            return Err(boxed("pulse worker gone"));
        }
        let ch = self.channels.max(1) as usize;
        let whole = samples.len() / ch * ch;
        if whole == 0 {
            return Err(boxed("pulse write must contain at least one full frame"));
        }
        let samples = &samples[..whole];
        let needed = samples.len() * self.format.bytes_per_sample();
        let mut buf = self.ret_rx.try_recv().unwrap_or_default();
        buf.resize(needed, 0);
        let packed = pack_i32(samples, self.format, &mut buf);
        debug_assert_eq!(packed, needed);
        let tx = self.tx.as_ref().expect("pulse output open");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut pending_buf = buf;
        loop {
            if self.dead.load(Ordering::SeqCst) {
                return Err(boxed("pulse worker gone"));
            }
            match tx.try_send(pending_buf) {
                Ok(()) => break,
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    return Err(boxed("pulse worker gone"));
                }
                Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                    if Instant::now() >= deadline {
                        self.abort.store(true, Ordering::SeqCst);
                        return Err(boxed("timed out waiting for PulseAudio buffer space"));
                    }
                    pending_buf = returned;
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        self.frames
            .fetch_add((samples.len() / ch) as u64, Ordering::SeqCst);
        Ok(())
    }

    fn frames_written(&self) -> u64 {
        self.frames.load(Ordering::SeqCst)
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        // The stream spec rate (the server resamples internally to the
        // sink rate) — reporting the source rate keeps the engine
        // resampler disengaged, as intended for shared mode.
        self.sample_rate
    }

    fn bits_per_sample(&self) -> u16 {
        self.bits
    }
    // is_bit_perfect() stays false (trait default).

    fn backend_name(&self) -> &'static str {
        "PulseAudio"
    }
}

impl Drop for PulseOutput {
    fn drop(&mut self) {
        // Closing the channel lets the worker drain and exit.
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn pulse_thread(
    rx: Receiver<Vec<u8>>,
    ret_tx: SyncSender<Vec<u8>>,
    rate: u32,
    channels: u16,
    pulse_format: PulseFormat,
    sample_bytes: u32,
    ready_tx: SyncSender<std::result::Result<(), String>>,
    abort: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
) {
    struct DeadGuard(Arc<AtomicBool>);
    impl Drop for DeadGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let _dead_guard = DeadGuard(dead);
    let mut ml = match Mainloop::new() {
        Some(m) => m,
        None => {
            let _ = ready_tx.send(Err("pa_mainloop_new failed".to_string()));
            return;
        }
    };
    let mut ctx = match libpulse_binding::context::Context::new(&ml, "Muktosur") {
        Some(c) => c,
        None => {
            let _ = ready_tx.send(Err("pa_context_new failed".to_string()));
            return;
        }
    };
    if let Err(e) = ctx.connect(None, ContextFlagSet::NOAUTOSPAWN, None) {
        let _ = ready_tx.send(Err(format!("pa_context_connect: {e}")));
        return;
    }
    let mut guard = 0u32;
    while ctx.get_state() != ContextState::Ready {
        if abort.load(Ordering::SeqCst) {
            ctx.disconnect();
            return;
        }
        if ctx.get_state() == ContextState::Failed {
            let _ = ready_tx.send(Err("PulseAudio context failed".to_string()));
            return;
        }
        ml.iterate(false);
        std::thread::sleep(Duration::from_millis(5));
        guard += 1;
        if guard > 1000 {
            let _ = ready_tx.send(Err("timed out waiting for PulseAudio server".to_string()));
            return;
        }
    }

    let spec = Spec {
        format: pulse_format,
        rate,
        channels: u8::try_from(channels).unwrap_or(2),
    };
    let mut stream = match libpulse_binding::stream::Stream::new(&mut ctx, "Muktosur", &spec, None)
    {
        Some(s) => s,
        None => {
            let _ = ready_tx.send(Err("pa_stream_new failed".to_string()));
            return;
        }
    };
    // ~200 ms server buffer cap so seeks/stops stay responsive in
    // shared mode (stale audio beyond this is discarded by design).
    let frame_bytes = (channels.max(1) as u32) * sample_bytes.max(1);
    let attr = libpulse_binding::def::BufferAttr {
        maxlength: (rate / 5).saturating_mul(frame_bytes),
        tlength: (rate / 10).saturating_mul(frame_bytes),
        prebuf: (rate / 10).saturating_mul(frame_bytes),
        minreq: (rate / 50).saturating_mul(frame_bytes),
        fragsize: 0,
    };
    if let Err(e) = stream.connect_playback(
        None,
        Some(&attr),
        libpulse_binding::stream::FlagSet::empty(),
        None,
        None,
    ) {
        // Retry with server defaults if our attrs are rejected.
        if let Err(e2) = stream.connect_playback(
            None,
            None,
            libpulse_binding::stream::FlagSet::empty(),
            None,
            None,
        ) {
            let _ = ready_tx.send(Err(format!("pa_stream_connect_playback: {e} / {e2}")));
            return;
        }
    }
    let mut guard = 0u32;
    while stream.get_state() != StreamState::Ready {
        if abort.load(Ordering::SeqCst) {
            let _ = stream.disconnect();
            ctx.disconnect();
            return;
        }
        if stream.get_state() == StreamState::Failed
            || stream.get_state() == StreamState::Terminated
        {
            let _ = ready_tx.send(Err("PulseAudio stream failed to start".to_string()));
            return;
        }
        ml.iterate(false);
        std::thread::sleep(Duration::from_millis(5));
        guard += 1;
        if guard > 1000 {
            let _ = ready_tx.send(Err("timed out waiting for PulseAudio stream".to_string()));
            return;
        }
    }
    let _ = ready_tx.send(Ok(()));

    let mut pending: Vec<u8> = Vec::new();
    let mut disconnected = false;
    let mut last_activity = Instant::now();
    let mut write_errors: u32 = 0;
    let frame = frame_bytes as usize;
    'outer: loop {
        if abort.load(Ordering::SeqCst) {
            break 'outer;
        }
        ml.iterate(false);
        match stream.get_state() {
            StreamState::Failed | StreamState::Terminated => break,
            _ => {}
        }
        if pending.is_empty() {
            if disconnected {
                // Channel closed and everything written: drain, then exit.
                let done = Arc::new(AtomicBool::new(false));
                let done2 = Arc::clone(&done);
                let _op = stream.drain(Some(Box::new(move |_success: bool| {
                    done2.store(true, Ordering::SeqCst);
                })));
                let deadline = Instant::now() + Duration::from_secs(2);
                while !done.load(Ordering::SeqCst)
                    && !abort.load(Ordering::SeqCst)
                    && Instant::now() < deadline
                {
                    ml.iterate(false);
                    std::thread::sleep(Duration::from_millis(1));
                }
                break 'outer;
            }
            match rx.try_recv() {
                Ok(bytes) => {
                    pending = bytes;
                    last_activity = Instant::now();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    let sleep_ms = if last_activity.elapsed() > Duration::from_millis(50) {
                        15
                    } else {
                        1
                    };
                    std::thread::sleep(Duration::from_millis(sleep_ms));
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    continue;
                }
            }
        }
        if disconnected && last_activity.elapsed() > Duration::from_secs(2) {
            // Bounded shutdown: do not hang Drop indefinitely on a stalled server.
            break 'outer;
        }
        match stream.get_state() {
            StreamState::Ready => {}
            _ => {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        }
        let writable = stream.writable_size().unwrap_or(0);
        let n = (writable.min(pending.len()) / frame) * frame;
        if n == 0 {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        match stream.write_copy(&pending[..n], 0, SeekMode::Relative) {
            Ok(()) => {
                write_errors = 0;
                pending.drain(..n);
                last_activity = Instant::now();
                if pending.is_empty() && pending.capacity() > 0 {
                    let _ = ret_tx.try_send(std::mem::take(&mut pending));
                }
            }
            Err(e) => {
                write_errors += 1;
                if write_errors >= 50 {
                    eprintln!("pulse: persistent write error ({e}); stopping stream");
                    break 'outer;
                }
                // Would-block races etc.: let the mainloop run and retry.
                ml.iterate(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    let _ = stream.disconnect();
    ctx.disconnect();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_format_matches_core_byte_width() {
        assert_eq!(pulse_format(SampleFormat::S16Le), PulseFormat::S16le);
        assert_eq!(pulse_format(SampleFormat::S24_3Le), PulseFormat::S24le);
        assert_eq!(pulse_format(SampleFormat::S24Le), PulseFormat::S24_32le);
        assert_eq!(pulse_format(SampleFormat::S32Le), PulseFormat::S32le);

        for (bits, expected_fmt, expected_pulse, expected_bytes) in [
            (0u16, SampleFormat::S32Le, PulseFormat::S32le, 4usize),
            (16, SampleFormat::S16Le, PulseFormat::S16le, 2),
            (24, SampleFormat::S24Le, PulseFormat::S24_32le, 4),
            (32, SampleFormat::S32Le, PulseFormat::S32le, 4),
        ] {
            let (fmt, _) = core_format_for(bits);
            assert_eq!(fmt, expected_fmt, "bits={bits}");
            let pf = pulse_format(fmt);
            assert_eq!(pf, expected_pulse, "bits={bits}");
            let spec = Spec {
                format: pf,
                rate: 48_000,
                channels: 1,
            };
            assert_eq!(fmt.bytes_per_sample(), expected_bytes, "bits={bits}");
            assert_eq!(spec.frame_size(), expected_bytes, "bits={bits}");
        }
    }
}
