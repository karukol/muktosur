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
}

/// Creates fresh outputs when a track's stream format changes
/// (Phase 2: only called when rate/channels/bits actually differ;
/// same-format gapless tracks keep the existing output untouched).
pub trait OutputFactory: Send {
    fn open(&mut self, info: muktosur_core::StreamInfo) -> Result<Box<dyn Output>>;
    /// Take back a retired output (default: drop it). Factory impls may
    /// cache it for reuse when a later track matches its format again.
    fn recycle(&mut self, _out: Box<dyn Output>) {}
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
