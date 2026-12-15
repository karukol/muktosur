//! Output backends behind a small trait.
//!
//! Phase 0 ships the deterministic test backends (null + raw file).
//! The ALSA hardware backend (feature `alsa`) and Pulse shared-mode
//! backend (Phase 5) implement this same trait.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub trait Output: Send {
    fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()>;
    fn frames_written(&self) -> u64;
    fn channels(&self) -> u16;
    /// Stream sample rate this output was negotiated for (48000 default
    /// for test backends that do not care).
    fn sample_rate(&self) -> u32 {
        48_000
    }
    /// Significant bits per sample this output was negotiated for.
    /// 0 = unknown/any (lossy sources decoded to full-range i32).
    fn bits_per_sample(&self) -> u16 {
        16
    }
    /// True only for a direct hardware path with no hidden conversions
    /// (ALSA `hw:`). Shared/sound-server outputs return false.
    fn is_bit_perfect(&self) -> bool {
        false
    }
    /// True if an underlying device reservation was yielded mid-stream to a
    /// higher-priority `ReserveDevice1` requester and the device must be
    /// dropped and reopened via the factory.
    fn is_released(&self) -> bool {
        false
    }
    /// Short human-readable backend label (`"ALSA"`, `"PipeWire"`, `"PulseAudio"`).
    fn backend_name(&self) -> &'static str {
        "Output"
    }
}

/// Creates fresh outputs when a track's stream format changes
/// (Phase 2: only called when rate/channels/bits actually differ;
/// same-format gapless tracks keep the existing output untouched).
pub trait OutputFactory: Send {
    fn open(&mut self, info: muktosur_core::StreamInfo) -> Result<Box<dyn Output>>;
    /// Take back a retired output (default: drop it). Factory impls may
    /// cache it for reuse when a later track matches its format again.
    fn recycle(&mut self, _out: Box<dyn Output>) {}
    /// Drop any external device reservation held on behalf of the active
    /// output (called immediately after dropping a released `Output`).
    fn release_reservation(&mut self) {}
    /// Clear any temporary yield state when starting a new explicit playback
    /// session so exclusive hardware access may be attempted again.
    fn reset_yield(&mut self) {}
}

/// Shared ALSA-exclusive -> PipeWire-native / Pulse-shared fallback factory
/// used by GUI and CLI.
#[cfg(any(feature = "alsa", feature = "pulse", feature = "pipewire"))]
pub struct DualOutputFactory {
    device: String,
    exclusive: bool,
    log_alsa_negotiated: bool,
    #[cfg(feature = "alsa")]
    reservation: Option<crate::output_alsa::DeviceReservation>,
    #[cfg(feature = "alsa")]
    yielded_to_requester: bool,
}

#[cfg(any(feature = "alsa", feature = "pulse", feature = "pipewire"))]
impl DualOutputFactory {
    pub fn new(device: impl Into<String>, exclusive: bool) -> Self {
        Self {
            device: device.into(),
            exclusive,
            log_alsa_negotiated: false,
            #[cfg(feature = "alsa")]
            reservation: None,
            #[cfg(feature = "alsa")]
            yielded_to_requester: false,
        }
    }

    pub fn with_log_alsa_negotiated(mut self, enable: bool) -> Self {
        self.log_alsa_negotiated = enable;
        self
    }

    fn open_pipewire(
        target: Option<&str>,
        info: muktosur_core::StreamInfo,
    ) -> Result<Box<dyn Output>> {
        #[cfg(feature = "pipewire")]
        {
            Ok(Box::new(
                crate::output_pipewire::PipeWireOutput::open_target(target, info)?,
            ))
        }
        #[cfg(not(feature = "pipewire"))]
        {
            let _ = (target, info);
            Err("PipeWire output needs --features pipewire (and libpipewire-0.3-dev)".into())
        }
    }

    fn open_pulse(
        info: muktosur_core::StreamInfo,
        fallback_err: Option<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Result<Box<dyn Output>> {
        #[cfg(feature = "pulse")]
        {
            let _ = fallback_err;
            Ok(Box::new(crate::output_pulse::PulseOutput::open(info)?))
        }
        #[cfg(not(feature = "pulse"))]
        {
            let _ = info;
            Err(fallback_err.unwrap_or_else(|| "pulse output needs --features pulse".into()))
        }
    }

    /// Open shared mode, preferring native PipeWire over PulseAudio fallback.
    fn open_shared(
        info: muktosur_core::StreamInfo,
        fallback_err: Option<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Result<Box<dyn Output>> {
        #[cfg(feature = "pipewire")]
        {
            match Self::open_pipewire(None, info) {
                Ok(out) => Ok(out),
                Err(pw_err) => {
                    #[cfg(feature = "pulse")]
                    {
                        eprintln!(
                            "muktosur: PipeWire shared output unavailable ({pw_err}); \
                             falling back to PulseAudio"
                        );
                        Self::open_pulse(info, fallback_err.or(Some(pw_err)))
                    }
                    #[cfg(not(feature = "pulse"))]
                    Err(fallback_err.unwrap_or(pw_err))
                }
            }
        }
        #[cfg(all(not(feature = "pipewire"), feature = "pulse"))]
        {
            Self::open_pulse(info, fallback_err)
        }
        #[cfg(all(not(feature = "pipewire"), not(feature = "pulse")))]
        {
            let _ = info;
            Err(fallback_err
                .unwrap_or_else(|| "shared output needs --features pipewire or pulse".into()))
        }
    }
}

#[cfg(any(feature = "alsa", feature = "pulse", feature = "pipewire"))]
impl OutputFactory for DualOutputFactory {
    fn release_reservation(&mut self) {
        #[cfg(feature = "alsa")]
        {
            if self.reservation.as_ref().is_some_and(|r| r.is_released()) {
                if !self.yielded_to_requester {
                    eprintln!(
                        "muktosur: ALSA {} released to higher-priority requester; \
                         falling back to shared output",
                        self.device
                    );
                }
                self.yielded_to_requester = true;
            }
            self.reservation = None;
        }
    }

    fn reset_yield(&mut self) {
        #[cfg(feature = "alsa")]
        {
            self.yielded_to_requester = false;
        }
    }

    fn open(&mut self, info: muktosur_core::StreamInfo) -> Result<Box<dyn Output>> {
        if self.device == "pipewire" {
            #[cfg(feature = "alsa")]
            {
                self.reservation = None;
            }
            return Self::open_pipewire(None, info);
        }
        if let Some(target) = self.device.strip_prefix("pipewire:") {
            #[cfg(feature = "alsa")]
            {
                self.reservation = None;
            }
            return Self::open_pipewire(Some(target), info);
        }
        // Shared mode requested explicitly, or device is the Pulse API.
        if self.device == "pulse" {
            #[cfg(feature = "alsa")]
            {
                self.reservation = None;
            }
            return Self::open_pulse(info, None);
        }
        if self.device.starts_with("hw:") && !self.exclusive {
            #[cfg(feature = "alsa")]
            {
                self.reservation = None;
            }
            return Self::open_shared(info, None);
        }
        #[cfg(feature = "alsa")]
        {
            use crate::output_alsa::{AcquireError, AlsaOutput, DeviceReservation};
            if self.reservation.as_ref().is_some_and(|r| r.is_released()) {
                if !self.yielded_to_requester {
                    eprintln!(
                        "muktosur: ALSA {} released to higher-priority requester; \
                         falling back to shared output",
                        self.device
                    );
                }
                self.yielded_to_requester = true;
                self.reservation = None;
            }
            if self.yielded_to_requester {
                return Self::open_shared(
                    info,
                    Some(
                        format!(
                            "ALSA device {} released to higher-priority requester",
                            self.device
                        )
                        .into(),
                    ),
                );
            }
            if self.device.starts_with("hw:") && self.reservation.is_none() {
                match DeviceReservation::acquire_detailed(&self.device) {
                    Ok(r) => self.reservation = Some(r),
                    Err(AcquireError::Refused(msg)) => {
                        eprintln!("muktosur: {msg}; falling back to shared output");
                        self.yielded_to_requester = true;
                        return Self::open_shared(info, Some(msg.into()));
                    }
                    Err(AcquireError::Unavailable(e)) => eprintln!(
                        "muktosur: device reservation for {} unavailable: {e} (continuing without)",
                        self.device
                    ),
                }
            }
            match AlsaOutput::open_with_reservation(&self.device, info, self.reservation.as_ref()) {
                Ok(out) => {
                    if self.log_alsa_negotiated {
                        println!("ALSA negotiated: {}", out.negotiated_description());
                    }
                    Ok(Box::new(out))
                }
                Err(e) => {
                    if self.device.starts_with("hw:") {
                        eprintln!(
                            "muktosur: ALSA {} failed ({e}); falling back to shared output",
                            self.device
                        );
                        self.reservation = None;
                        // Don't retry (and re-block on) reservation acquisition
                        // at every later format reopen this session.
                        self.yielded_to_requester = true;
                        Self::open_shared(info, Some(e))
                    } else {
                        Err(e)
                    }
                }
            }
        }
        #[cfg(not(feature = "alsa"))]
        {
            let _ = info;
            Err("ALSA output needs --features alsa (and libasound2-dev)".into())
        }
    }
}

/// Discards everything, counts frames. For engine tests and benchmarks.
pub struct NullOutput {
    channels: u16,
    frames: u64,
}

impl NullOutput {
    pub fn new(channels: u16) -> Self {
        Self {
            channels,
            frames: 0,
        }
    }
}

impl Output for NullOutput {
    fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
        let ch = self.channels.max(1) as usize;
        self.frames += (samples.len() / ch) as u64;
        Ok(())
    }
    fn frames_written(&self) -> u64 {
        self.frames
    }
    fn channels(&self) -> u16 {
        self.channels
    }
}

/// Writes canonical left-justified i32 as raw little-endian samples.
/// Used by golden-output integration tests (decode → process → compare).
pub struct FileOutput {
    writer: BufWriter<File>,
    channels: u16,
    frames: u64,
    scratch: Vec<u8>,
}

impl FileOutput {
    pub fn create(path: &Path, channels: u16) -> Result<Self> {
        Ok(Self {
            writer: BufWriter::new(File::create(path)?),
            channels,
            frames: 0,
            scratch: Vec::new(),
        })
    }
}

impl Output for FileOutput {
    fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
        self.scratch.clear();
        self.scratch.reserve(samples.len() * 4);
        for s in samples {
            self.scratch.extend_from_slice(&s.to_le_bytes());
        }
        self.writer.write_all(&self.scratch)?;
        let ch = self.channels.max(1) as usize;
        self.frames += (samples.len() / ch) as u64;
        Ok(())
    }
    fn frames_written(&self) -> u64 {
        self.frames
    }
    fn channels(&self) -> u16 {
        self.channels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_output_counts_frames() {
        let mut out = NullOutput::new(2);
        out.write_interleaved_i32(&[0; 200]).unwrap();
        assert_eq!(out.frames_written(), 100);
    }
}
