//! Shared types for Muktosur.
//!
//! Canonical in-engine sample representation: interleaved **i32, left-justified**
//! (a 16-bit sample is shifted left by 16, a 24-bit sample by 8). This represents
//! 16/24/32-bit sources exactly and lets the bit-perfect fast path pack straight
//! to the negotiated ALSA device format with no float conversion.

pub mod dsp;

/// ALSA PCM sample formats we negotiate with hardware devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    /// `S16_LE` — 16-bit signed little-endian, 2 bytes/sample.
    S16Le,
    /// `S24_3LE` — packed 24-bit signed little-endian, 3 bytes/sample.
    S24_3Le,
    /// `S24_LE` — 24-bit in the low three bytes of a 32-bit word, 4 bytes/sample.
    S24Le,
    /// `S32_LE` — 32-bit signed little-endian, 4 bytes/sample.
    S32Le,
}

impl SampleFormat {
    pub fn bytes_per_sample(self) -> usize {
        match self {
            SampleFormat::S16Le => 2,
            SampleFormat::S24_3Le => 3,
            SampleFormat::S24Le | SampleFormat::S32Le => 4,
        }
    }

    /// Significant bits carried by this format.
    pub fn bits(self) -> u16 {
        match self {
            SampleFormat::S16Le => 16,
            SampleFormat::S24_3Le | SampleFormat::S24Le => 24,
            SampleFormat::S32Le => 32,
        }
    }

    /// Device-format negotiation order for a source of `bits_per_sample`
    /// (0 = unknown, e.g. lossy codecs): native depth first, then wider
    /// containers. Never narrower than the source except for unknown-bit
    /// sources, whose canonical form is 32-bit decoded samples.
    pub fn candidates_for(bits_per_sample: u16) -> &'static [SampleFormat] {
        match bits_per_sample {
            0 => &[
                SampleFormat::S32Le,
                SampleFormat::S24_3Le,
                SampleFormat::S24Le,
                SampleFormat::S16Le,
            ],
            1..=16 => &[
                SampleFormat::S16Le,
                SampleFormat::S24_3Le,
                SampleFormat::S24Le,
                SampleFormat::S32Le,
            ],
            17..=24 => &[
                SampleFormat::S24_3Le,
                SampleFormat::S24Le,
                SampleFormat::S32Le,
            ],
            _ => &[SampleFormat::S32Le],
        }
    }
}

/// Properties of a decoded audio stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamInfo {
    pub sample_rate: u32,
    pub channels: u16,
    /// Bits per sample in the *source* (e.g. 16 for a 16-bit FLAC).
    pub bits_per_sample: u16,
    /// ReplayGain tags as read from the file (Phase 3); None = untagged.
    pub replaygain_track_db: Option<f64>,
    pub replaygain_album_db: Option<f64>,
    pub replaygain_peak: Option<f64>,
}

impl StreamInfo {
    pub fn frames_per_second(self) -> f64 {
        self.sample_rate as f64
    }

    pub fn duration_seconds(self, frames: u64) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            frames as f64 / self.sample_rate as f64
        }
    }
}

/// Pack left-justified i32 samples into `format`, writing into `out`.
/// Returns the number of bytes written. Packing from a wider canonical
/// representation to a narrower target is a plain shift: lossless as long as
/// the caller negotiated a target at least as wide as the source
/// (see the gapless bit-depth rule in PLAN.md).
pub fn pack_i32(input: &[i32], format: SampleFormat, out: &mut [u8]) -> usize {
    let bps = format.bytes_per_sample();
    debug_assert!(out.len() >= input.len() * bps);
    for (i, &sample) in input.iter().enumerate() {
        let dst = &mut out[i * bps..(i + 1) * bps];
        match format {
            SampleFormat::S16Le => {
                let v = (sample >> 16) as i16;
                dst.copy_from_slice(&v.to_le_bytes());
            }
            SampleFormat::S24_3Le => {
                let v = sample >> 8;
                dst[0] = v as u8;
                dst[1] = (v >> 8) as u8;
                dst[2] = (v >> 16) as u8;
            }
            SampleFormat::S24Le => {
                // 24-bit value in low three bytes, sign-extended above.
                let v = sample >> 8;
                dst.copy_from_slice(&v.to_le_bytes());
            }
            SampleFormat::S32Le => {
                dst.copy_from_slice(&sample.to_le_bytes());
            }
        }
    }
    input.len() * bps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_s16_shifts_left_justified_i32() {
        let input = [0x1234_0000i32, -1 << 16, i32::MIN];
        let mut out = [0u8; 6];
        let n = pack_i32(&input, SampleFormat::S16Le, &mut out);
        assert_eq!(n, 6);
        assert_eq!(out, [0x34, 0x12, 0xFF, 0xFF, 0x00, 0x80]);
    }

    #[test]
    fn pack_s24_3_takes_top_24_bits() {
        let input = [0x1234_5600i32, -256];
        let mut out = [0u8; 6];
        let n = pack_i32(&input, SampleFormat::S24_3Le, &mut out);
        assert_eq!(n, 6);
        assert_eq!(out, [0x56, 0x34, 0x12, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn pack_s24_le_low_three_bytes_sign_extended() {
        let input = [0x1234_5600i32, -256];
        let mut out = [0u8; 8];
        let n = pack_i32(&input, SampleFormat::S24Le, &mut out);
        assert_eq!(n, 8);
        assert_eq!(out, [0x56, 0x34, 0x12, 0x00, 0xFF, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn negotiation_never_narrows_known_sources() {
        assert_eq!(SampleFormat::candidates_for(24)[0], SampleFormat::S24_3Le);
        assert!(!SampleFormat::candidates_for(24).contains(&SampleFormat::S16Le));
        assert_eq!(SampleFormat::candidates_for(32), &[SampleFormat::S32Le]);
        assert_eq!(SampleFormat::candidates_for(0)[0], SampleFormat::S32Le);
    }

    #[test]
    fn pack_s32_is_identity() {
        let input = [0x1234_5678i32, -42];
        let mut out = [0u8; 8];
        let n = pack_i32(&input, SampleFormat::S32Le, &mut out);
        assert_eq!(n, 8);
        assert_eq!(&out[..4], &input[0].to_le_bytes());
        assert_eq!(&out[4..], &input[1].to_le_bytes());
    }

    #[test]
    fn stream_info_duration() {
        let info = StreamInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 24,
            replaygain_track_db: None,
            replaygain_album_db: None,
            replaygain_peak: None,
        };
        assert_eq!(info.duration_seconds(48_000), 1.0);
        assert_eq!(info.duration_seconds(0), 0.0);
    }
}
