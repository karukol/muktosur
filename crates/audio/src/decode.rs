//! Symphonia-backed streaming decoding (symphonia 0.6 API).
//!
//! [`SymphoniaDecoder`] pulls packets, decodes to interleaved i32, and
//! serves caller-sized chunks. `probe_decode` is a thin wrapper used by
//! the Phase 0 spikes.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use muktosur_core::StreamInfo;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{Metadata, MetadataOptions, RawValue as MetaValue, StandardTag};
use symphonia::core::units::{TimeBase, Timestamp};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
pub struct ProbeResult {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub total_frames: u64,
    /// First few interleaved samples, for eyeballing offsets (priming spike).
    pub first_samples: Vec<i32>,
}

/// Streaming decoder over a Symphonia media source.
pub struct SymphoniaDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    info: StreamInfo,
    pending: VecDeque<i32>,
    scratch: Vec<i32>,
    eof: bool,
    time_base: TimeBase,
    /// Frames still to discard after an Accurate seek (seek landed at or
    /// before the target; the wrapper drops the difference sample-exactly).
    skip_frames: u64,
    /// AAC-in-MP4 priming: frames to skip at stream start (and added to
    /// seek targets). 0 for non-MP4 / lossless sources.
    trim_start_frames: u64,
    /// Raw decoded frame index (priming included) at which valid audio
    /// ends; decoded frames at/after this are padding and dropped.
    trim_end_raw: Option<u64>,
    raw_frames_decoded: u64,
    duration_frames: Option<u64>,
}

impl SymphoniaDecoder {
    pub fn open(path: &Path) -> Result<Self> {
        let file: Box<dyn MediaSource + Send> = Box::new(File::open(path)?);
        let ext = path.extension().and_then(|e| e.to_str());
        let mut decoder = Self::open_source(file, ext)?;
        // AAC-in-MP4 priming/padding trim (Symphonia's MP4 demuxer parses
        // `elst` and discards it; `iTunSMPB` is unread — see PLAN.md).
        if matches!(ext, Some("m4a" | "mp4" | "m4b" | "M4A" | "MP4")) {
            if let Ok(mut f) = File::open(path) {
                if let Some(raw) = parse_mp4_trim(&mut f) {
                    let trim = resolve_trim(raw, decoder.info.sample_rate);
                    decoder.apply_trim(trim);
                }
            }
        }
        Ok(decoder)
    }

    fn apply_trim(&mut self, trim: Mp4Trim) {
        self.trim_start_frames = trim.priming_frames;
        self.trim_end_raw = Some(trim.priming_frames + trim.total_frames);
        self.skip_frames = trim.priming_frames;
        self.raw_frames_decoded = 0;
    }

    pub fn open_source(
        source: Box<dyn MediaSource + Send>,
        extension: Option<&str>,
    ) -> Result<Self> {
        let mss = MediaSourceStream::new(source, Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = extension {
            hint.with_extension(ext);
        }

        // Decoder-side gapless trimming on (MP3/LAME, FLAC). AAC-in-MP4
        // priming still needs wrapper-level trim (PLAN.md, Spike D).
        let mut probe = symphonia::core::formats::probe::Probe::new();
        symphonia::default::register_enabled_formats(&mut probe);
        #[cfg(feature = "wavpack")]
        probe.register_format_at_tier::<symphonia_codec_wavpack::WavPackReader>(
            symphonia::core::common::Tier::Fallback,
        );
        let mut format = probe.probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or("no audio track found")?
            .clone();
        let audio_params = track
            .codec_params
            .as_ref()
            .and_then(|cp| cp.audio())
            .ok_or("track has no audio codec parameters")?
            .clone();

        let (rg_track, rg_album, rg_peak) = {
            let metadata = format.metadata();
            read_replaygain_tags(&metadata)
        };
        let info = StreamInfo {
            sample_rate: audio_params.sample_rate.unwrap_or(0),
            channels: audio_params
                .channels
                .as_ref()
                .map(|c| c.count() as u16)
                .unwrap_or(0),
            bits_per_sample: audio_params.bits_per_sample.unwrap_or(0) as u16,
            replaygain_track_db: rg_track,
            replaygain_album_db: rg_album,
            replaygain_peak: rg_peak,
        };

        let time_base = track
            .time_base
            .unwrap_or_else(|| TimeBase::try_from_recip(info.sample_rate).unwrap_or_default());

        let duration_frames = track
            .duration
            .map(|d| ts_to_frames(Timestamp::from(d.get() as i64), time_base, info.sample_rate));

        // Opus: symphonia-opus does not trim preskip itself (the caller
        // must discard it), and the Ogg demuxer does not trim end
        // padding — reuse the MP4 trim machinery with the OpusHead
        // pre-skip and the container duration.
        #[allow(unused_mut)]
        let mut opus_trim: (u64, Option<u64>) = (0, None);
        #[cfg(feature = "opus")]
        {
            use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
            if audio_params.codec == CODEC_ID_OPUS {
                if let Some(extra) = &audio_params.extra_data {
                    if extra.len() >= 12 && &extra[0..8] == b"OpusHead" {
                        let preskip = u16::from_le_bytes([extra[10], extra[11]]) as u64;
                        // Ogg granule-position duration counts raw
                        // samples including preskip, unlike iTunSMPB
                        // totals — so the raw end is the duration itself.
                        opus_trim = (preskip, duration_frames);
                    }
                }
            }
        }

        let dec_opts = AudioDecoderOptions::default().gapless(true);
        let mut registry = symphonia::core::codecs::registry::CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        #[cfg(feature = "opus")]
        registry.register_audio_decoder_at_tier::<symphonia_opus::OpusDecoder>(
            symphonia::core::common::Tier::Fallback,
        );
        #[cfg(feature = "wavpack")]
        registry.register_audio_decoder_at_tier::<symphonia_codec_wavpack::WavPackDecoder>(
            symphonia::core::common::Tier::Fallback,
        );
        let decoder = registry.make_audio_decoder(&audio_params, &dec_opts)?;

        Ok(Self {
            format,
            decoder,
            track_id: track.id,
            info,
            pending: VecDeque::new(),
            scratch: Vec::new(),
            eof: false,
            time_base,
            skip_frames: opus_trim.0,
            trim_start_frames: opus_trim.0,
            trim_end_raw: opus_trim.1,
            raw_frames_decoded: 0,
            duration_frames,
        })
    }

    pub fn stream_info(&self) -> StreamInfo {
        self.info
    }

    /// Container tags + duration for playlist display.
    pub fn track_metadata(&mut self) -> TrackMetadata {
        let (title, artist, album) = {
            let metadata = self.format.metadata();
            read_tag_strings(&metadata)
        };
        TrackMetadata {
            title,
            artist,
            album,
            duration_frames: self.duration_frames,
            info: self.info,
        }
    }

    /// Seek to `target_frames` (sample-accurate from the caller's view).
    /// Demuxer Accurate seek may land before the target; the difference is
    /// discarded from decoded packets in `next_chunk`.
    pub fn seek(&mut self, target_frames: u64) -> Result<()> {
        self.pending.clear();
        self.eof = false;
        // Caller targets are in trimmed (valid-audio) timeline; the raw
        // stream starts `trim_start_frames` earlier (AAC priming).
        let raw_target = target_frames + self.trim_start_frames;
        let seeked = self.format.seek(
            SeekMode::Accurate,
            SeekTo::Timestamp {
                ts: Timestamp::from(raw_target as i64),
                track_id: self.track_id,
            },
        )?;
        self.decoder.reset();
        let actual_frames = ts_to_frames(seeked.actual_ts, self.time_base, self.info.sample_rate);
        self.raw_frames_decoded = actual_frames;
        self.skip_frames = raw_target.saturating_sub(actual_frames);
        Ok(())
    }

    /// Fill `out` with interleaved i32 samples. Returns samples written;
    /// 0 means end of stream (a short return also signals the tail).
    pub fn next_chunk(&mut self, out: &mut [i32]) -> Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.pending.len() < out.len() && !self.eof {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => {
                    self.eof = true;
                    break;
                }
                Err(e) => return Err(Box::new(e)),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let decoded = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(Error::DecodeError(_)) => continue,
                Err(e) => return Err(Box::new(e)),
            };
            self.scratch.resize(decoded.samples_interleaved(), 0);
            decoded.copy_to_slice_interleaved(&mut self.scratch);
            let channels = decoded.spec().channels().count().max(1);
            let packet_frames = (self.scratch.len() / channels) as u64;
            let raw_start = self.raw_frames_decoded;
            self.raw_frames_decoded += packet_frames;
            let mut dropped_frames: u64 = 0;
            if self.skip_frames > 0 {
                let skip_samples = (self.skip_frames as usize).saturating_mul(channels);
                let drop_n = skip_samples.min(self.scratch.len());
                dropped_frames = (drop_n / channels) as u64;
                self.scratch.drain(..drop_n);
                self.skip_frames -= dropped_frames;
            }
            if let Some(end_raw) = self.trim_end_raw {
                let valid_from = raw_start + dropped_frames;
                if valid_from >= end_raw {
                    self.scratch.clear();
                } else if raw_start + packet_frames > end_raw {
                    let keep_frames = (end_raw - valid_from) as usize;
                    self.scratch.truncate(keep_frames.saturating_mul(channels));
                }
            }
            self.pending.extend(&self.scratch);
        }
        let n = out.len().min(self.pending.len());
        for slot in out.iter_mut().take(n) {
            *slot = self.pending.pop_front().expect("pending len checked");
        }
        Ok(n)
    }
}

/// Embedded cover art (first visual) from a media file.
#[derive(Debug, Clone)]
pub struct CoverArt {
    pub mime: String,
    pub data: Vec<u8>,
}

pub fn read_cover_art(path: &Path) -> Result<Option<CoverArt>> {
    let mut format = {
        let file = Box::new(File::open(path)?);
        let source: Box<dyn MediaSource + Send> = file;
        let mss = MediaSourceStream::new(source, Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        symphonia::default::get_probe().probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )?
    };
    let metadata = format.metadata();
    if let Some(rev) = metadata.current() {
        if let Some(vis) = rev.media.visuals.first() {
            return Ok(Some(CoverArt {
                mime: vis
                    .media_type
                    .clone()
                    .unwrap_or_else(|| "image/jpeg".to_string()),
                data: vis.data.to_vec(),
            }));
        }
    }
    Ok(None)
}

/// Read display tags + stream info without decoding audio.
pub fn read_metadata(path: &Path) -> Result<TrackMetadata> {
    let mut decoder = SymphoniaDecoder::open(path)?;
    Ok(decoder.track_metadata())
}

/// Decode an entire file, counting frames (Phase 0 probe tool).
pub fn probe_decode(path: &Path) -> Result<ProbeResult> {
    let mut decoder = SymphoniaDecoder::open(path)?;
    let info = decoder.stream_info();
    let channels = info.channels.max(1) as usize;

    let mut buf = vec![0i32; 8192 * channels];
    let mut total_frames: u64 = 0;
    let mut first_samples: Vec<i32> = Vec::new();
    loop {
        let n = decoder.next_chunk(&mut buf)?;
        if n == 0 {
            break;
        }
        total_frames += (n / channels) as u64;
        if first_samples.len() < 16 {
            let take = (16 - first_samples.len()).min(n);
            first_samples.extend_from_slice(&buf[..take]);
        }
        if n < buf.len() {
            break;
        }
    }

    Ok(ProbeResult {
        sample_rate: info.sample_rate,
        channels: info.channels,
        bits_per_sample: info.bits_per_sample,
        total_frames,
        first_samples,
    })
}

/// AAC-in-MP4 gapless trim info, in valid-audio (trimmed) frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4Trim {
    pub priming_frames: u64,
    pub total_frames: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawMp4Trim {
    /// iTunSMPB: values are already PCM frames.
    Frames { priming: u64, total: u64 },
    /// Edit list: segment_duration in movie timescale,
    /// media_time in media timescale.
    Elst {
        segment_duration: u64,
        media_time: u64,
        movie_timescale: u64,
        media_timescale: u64,
    },
}

fn resolve_trim(raw: RawMp4Trim, sample_rate: u32) -> Mp4Trim {
    match raw {
        RawMp4Trim::Frames { priming, total } => Mp4Trim {
            priming_frames: priming,
            total_frames: total,
        },
        RawMp4Trim::Elst {
            segment_duration,
            media_time,
            movie_timescale,
            media_timescale,
        } => {
            let conv = |v: u64, timescale: u64| -> u64 {
                if timescale == 0 || sample_rate == 0 {
                    v
                } else {
                    (v as u128 * sample_rate as u128 / timescale as u128) as u64
                }
            };
            Mp4Trim {
                priming_frames: conv(media_time, media_timescale),
                total_frames: conv(segment_duration, movie_timescale),
            }
        }
    }
}

#[derive(Default)]
struct Mp4Scan {
    movie_timescale: u64,
    media_timescale: u64,
    elst: Option<(u64, i64)>,
    moov_range: Option<(u64, u64)>,
}

fn parse_mp4_trim<R: Read + Seek>(r: &mut R) -> Option<RawMp4Trim> {
    let file_len = r.seek(SeekFrom::End(0)).ok()?;
    r.seek(SeekFrom::Start(0)).ok()?;
    let mut scan = Mp4Scan::default();
    walk_boxes(r, 0, file_len, 0, &mut scan).ok()?;

    if let Some((start, size)) = scan.moov_range {
        if size <= 32 * 1024 * 1024 {
            let mut moov = vec![0u8; size as usize];
            if r.seek(SeekFrom::Start(start)).is_ok() && r.read_exact(&mut moov).is_ok() {
                if let Some((priming, total)) = find_itunsmpb(&moov) {
                    return Some(RawMp4Trim::Frames { priming, total });
                }
            }
        }
    }
    if let Some((segment_duration, media_time)) = scan.elst {
        if scan.movie_timescale > 0 && scan.media_timescale > 0 && media_time >= 0 {
            return Some(RawMp4Trim::Elst {
                segment_duration,
                media_time: media_time as u64,
                movie_timescale: scan.movie_timescale,
                media_timescale: scan.media_timescale,
            });
        }
    }
    None
}

fn walk_boxes<R: Read + Seek>(
    r: &mut R,
    start: u64,
    end: u64,
    depth: u32,
    scan: &mut Mp4Scan,
) -> std::io::Result<()> {
    if depth > 8 {
        return Ok(());
    }
    let mut pos = start;
    while pos + 8 <= end {
        r.seek(SeekFrom::Start(pos))?;
        let mut hdr = [0u8; 8];
        r.read_exact(&mut hdr)?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (size, header): (u64, u64) = match size32 {
            0 => (end - pos, 8),
            1 => {
                let mut b = [0u8; 8];
                r.read_exact(&mut b)?;
                (u64::from_be_bytes(b), 16)
            }
            s => (s as u64, 8),
        };
        if size < header || pos + size > end {
            break;
        }
        let payload = pos + header;
        let payload_end = pos + size;
        match &typ {
            b"moov" => {
                scan.moov_range = Some((payload, payload_end - payload));
                walk_boxes(r, payload, payload_end, depth + 1, scan)?;
            }
            b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"udta" => {
                walk_boxes(r, payload, payload_end, depth + 1, scan)?;
            }
            b"meta" => {
                if payload + 4 <= payload_end {
                    walk_boxes(r, payload + 4, payload_end, depth + 1, scan)?;
                }
            }
            b"mvhd" => {
                if scan.movie_timescale == 0 {
                    scan.movie_timescale = read_timescale(r, payload, payload_end)?;
                }
            }
            b"mdhd" => {
                if scan.media_timescale == 0 {
                    scan.media_timescale = read_timescale(r, payload, payload_end)?;
                }
            }
            b"elst" if scan.elst.is_none() => {
                scan.elst = read_elst(r, payload, payload_end)?;
            }
            _ => {}
        }
        pos += size;
    }
    Ok(())
}

fn read_timescale<R: Read + Seek>(r: &mut R, payload: u64, end: u64) -> std::io::Result<u64> {
    let n = (end - payload).min(24) as usize;
    if n < 4 {
        return Ok(0);
    }
    let mut buf = [0u8; 24];
    r.seek(SeekFrom::Start(payload))?;
    r.read_exact(&mut buf[..n])?;
    let off = if buf[0] == 1 { 20 } else { 12 };
    if n < off + 4 {
        return Ok(0);
    }
    Ok(u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as u64)
}

fn read_elst<R: Read + Seek>(
    r: &mut R,
    payload: u64,
    end: u64,
) -> std::io::Result<Option<(u64, i64)>> {
    if end - payload < 8 {
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    r.seek(SeekFrom::Start(payload))?;
    r.read_exact(&mut hdr)?;
    let version = hdr[0];
    let count = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    let entry_size: u64 = if version == 1 { 20 } else { 12 };
    for i in 0..count {
        let off = payload + 8 + i * entry_size;
        if off + entry_size > end {
            break;
        }
        let mut e = vec![0u8; entry_size as usize];
        r.seek(SeekFrom::Start(off))?;
        r.read_exact(&mut e)?;
        let (seg, media) = if version == 1 {
            (
                u64::from_be_bytes([e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7]]),
                i64::from_be_bytes([e[8], e[9], e[10], e[11], e[12], e[13], e[14], e[15]]),
            )
        } else {
            (
                u32::from_be_bytes([e[0], e[1], e[2], e[3]]) as u64,
                i32::from_be_bytes([e[4], e[5], e[6], e[7]]) as i64,
            )
        };
        if media >= 0 {
            return Ok(Some((seg, media)));
        }
    }
    Ok(None)
}

fn find_itunsmpb(bytes: &[u8]) -> Option<(u64, u64)> {
    let needle: &[u8] = b"iTunSMPB";
    let mut from = 0usize;
    while from + needle.len() <= bytes.len() {
        let rel = bytes[from..]
            .windows(needle.len())
            .position(|w| w == needle)?;
        let start = from + rel + needle.len();
        let tokens = hex_tokens(&bytes[start..]);
        if tokens.len() >= 4 {
            let parse = |t: &str| u64::from_str_radix(t, 16).ok();
            if let (Some(_), Some(priming), Some(_), Some(total)) = (
                parse(&tokens[0]),
                parse(&tokens[1]),
                parse(&tokens[2]),
                parse(&tokens[3]),
            ) {
                if priming < 1_000_000 && total > 0 && total < 1_000_000_000_000 {
                    return Some((priming, total));
                }
            }
        }
        from = start;
    }
    None
}

fn hex_tokens(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for &b in bytes {
        if b.is_ascii_hexdigit() {
            cur.push(b as char);
        } else {
            if cur.len() >= 8 {
                out.push(std::mem::take(&mut cur));
                if out.len() >= 4 {
                    break;
                }
            }
            cur.clear();
        }
    }
    if cur.len() >= 8 && out.len() < 4 {
        out.push(cur);
    }
    out
}

/// Extract ReplayGain track/album gain + peak from container tags
/// (Vorbis comments in FLAC/OGG, ID3v2 TXXX in MP3/WAV, MP4 atoms).
fn read_replaygain_tags(metadata: &Metadata) -> (Option<f64>, Option<f64>, Option<f64>) {
    let (mut track, mut album, mut peak) = (None, None, None);
    if let Some(rev) = metadata.current() {
        for tag in &rev.media.tags {
            let value: Option<f64> = match &tag.raw.value {
                MetaValue::String(s) => s
                    .trim()
                    .to_ascii_lowercase()
                    .trim_end_matches("db")
                    .trim()
                    .parse()
                    .ok(),
                MetaValue::Float(f) => Some(*f),
                MetaValue::UnsignedInt(u) => Some(*u as f64),
                MetaValue::SignedInt(i) => Some(*i as f64),
                _ => None,
            };
            match tag.raw.key.to_ascii_lowercase().as_str() {
                "replaygain_track_gain" => track = value,
                "replaygain_album_gain" => album = value,
                "replaygain_track_peak" | "replaygain_album_peak" if peak.is_none() => {
                    peak = value;
                }
                _ => {}
            }
        }
    }
    (track, album, peak)
}

/// Display metadata for playlist rows.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackMetadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_frames: Option<u64>,
    pub info: StreamInfo,
}

fn read_tag_strings(metadata: &Metadata) -> (Option<String>, Option<String>, Option<String>) {
    let (mut title, mut artist, mut album) = (None, None, None);
    if let Some(rev) = metadata.current() {
        for tag in &rev.media.tags {
            if let Some(std) = &tag.std {
                match std {
                    StandardTag::TrackTitle(s) => {
                        if title.is_none() {
                            title = Some(s.to_string());
                        }
                    }
                    StandardTag::Artist(s) => {
                        if artist.is_none() {
                            artist = Some(s.to_string());
                        }
                    }
                    StandardTag::Album(s) => {
                        if album.is_none() {
                            album = Some(s.to_string());
                        }
                    }
                    StandardTag::AlbumArtist(s) if artist.is_none() => {
                        artist = Some(s.to_string());
                    }
                    _ => {}
                }
            }
            if let MetaValue::String(s) = &tag.raw.value {
                match tag.raw.key.to_ascii_lowercase().as_str() {
                    "title" if title.is_none() => title = Some(s.to_string()),
                    "artist" | "albumartist" | "album_artist" if artist.is_none() => {
                        artist = Some(s.to_string())
                    }
                    "album" if album.is_none() => album = Some(s.to_string()),
                    _ => {}
                }
            }
        }
    }
    (title, artist, album)
}

/// Convert a timestamp in `time_base` units to sample frames.
/// seconds = ts × numer/denom; frames = seconds × sample_rate.
fn ts_to_frames(ts: Timestamp, time_base: TimeBase, sample_rate: u32) -> u64 {
    if sample_rate == 0 {
        return 0;
    }
    let frames = i128::from(ts.get()) * i128::from(time_base.numer.get()) * i128::from(sample_rate)
        / i128::from(time_base.denom.get());
    u64::try_from(frames).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn wav16_mono(samples: &[i16], sample_rate: u32) -> Vec<u8> {
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    #[test]
    fn streams_left_justified_i32() {
        let bytes = wav16_mono(&[0, 1000, -1000, 32767, -32768], 8000);
        let source: Box<dyn MediaSource + Send> = Box::new(Cursor::new(bytes));
        let mut decoder = SymphoniaDecoder::open_source(source, Some("wav")).unwrap();
        assert_eq!(decoder.stream_info().sample_rate, 8000);
        assert_eq!(decoder.stream_info().channels, 1);
        let mut buf = [0i32; 16];
        let n = decoder.next_chunk(&mut buf).unwrap();
        assert_eq!(n, 5);
        assert_eq!(
            &buf[..5],
            &[0, 1000 << 16, -1000 << 16, 32767 << 16, i32::MIN]
        );
        assert_eq!(decoder.next_chunk(&mut buf).unwrap(), 0);
    }

    #[test]
    fn seek_is_sample_accurate() {
        let samples: Vec<i16> = (0..48_000).map(|i| (i % 30_000) as i16).collect();
        let bytes = wav16_mono(&samples, 48_000);
        let source: Box<dyn MediaSource + Send> = Box::new(Cursor::new(bytes));
        let mut decoder = SymphoniaDecoder::open_source(source, Some("wav")).unwrap();

        decoder.seek(12_345).unwrap();
        let mut buf = [0i32; 8];
        let n = decoder.next_chunk(&mut buf).unwrap();
        assert_eq!(n, 8);
        let expected: Vec<i32> = samples[12_345..12_353]
            .iter()
            .map(|s| (*s as i32) << 16)
            .collect();
        assert_eq!(&buf[..], &expected[..]);

        decoder.seek(0).unwrap();
        let n = decoder.next_chunk(&mut buf).unwrap();
        assert_eq!(n, 8);
        assert_eq!(buf[0], 0);
        assert_eq!(buf[1], 1 << 16);
    }

    fn mp4_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        v.extend_from_slice(typ);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn parses_elst_trim_from_mp4_boxes() {
        let mut mvhd = vec![0u8; 20];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mut mdhd = vec![0u8; 20];
        mdhd[12..16].copy_from_slice(&48_000u32.to_be_bytes());
        let mut elst = vec![0u8, 0, 0, 0];
        elst.extend_from_slice(&1u32.to_be_bytes());
        elst.extend_from_slice(&1000u32.to_be_bytes()); // segment: 1s @ movie ts 1000
        elst.extend_from_slice(&1024i32.to_be_bytes()); // media_time: priming
        elst.extend_from_slice(&[0, 1, 0, 0]);
        let mdia = mp4_box(b"mdia", &mp4_box(b"mdhd", &mdhd));
        let edts = mp4_box(b"edts", &mp4_box(b"elst", &elst));
        let mut trak = mdia;
        trak.extend_from_slice(&edts);
        let trak = mp4_box(b"trak", &trak);
        let mut moov_payload = mp4_box(b"mvhd", &mvhd);
        moov_payload.extend_from_slice(&trak);
        let mut file = mp4_box(b"ftyp", &[0u8; 8]);
        file.extend_from_slice(&mp4_box(b"moov", &moov_payload));

        let raw = parse_mp4_trim(&mut Cursor::new(file)).unwrap();
        assert_eq!(
            raw,
            RawMp4Trim::Elst {
                segment_duration: 1000,
                media_time: 1024,
                movie_timescale: 1000,
                media_timescale: 48_000,
            }
        );
        let trim = resolve_trim(raw, 48_000);
        assert_eq!(trim.priming_frames, 1024);
        assert_eq!(trim.total_frames, 48_000);
    }

    #[test]
    #[ignore = "needs ffmpeg binary"]
    fn cover_art_from_flac_with_attached_picture() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("muktosur-cover-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("cover.png");
        let out = dir.join("tagged.flac");
        let st = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:d=1",
                "-frames:v",
                "1",
            ])
            .arg(&png)
            .status()
            .expect("run ffmpeg");
        assert!(st.success());
        let st = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-i",
            ])
            .arg(&png)
            .args([
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-c:a",
                "flac",
                "-c:v",
                "png",
                "-disposition:v:0",
                "attached_pic",
            ])
            .arg(&out)
            .status()
            .expect("run ffmpeg");
        assert!(st.success());
        let art = read_cover_art(&out).unwrap().expect("embedded cover art");
        assert_eq!(art.mime, "image/png");
        assert!(art.data.len() > 50, "png bytes present");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn trim_drops_priming_and_padding() {
        let samples: Vec<i16> = (0..100).collect();
        let bytes = wav16_mono(&samples, 48_000);
        let source: Box<dyn MediaSource + Send> = Box::new(Cursor::new(bytes));
        let mut decoder = SymphoniaDecoder::open_source(source, Some("wav")).unwrap();
        // Simulate an AAC file with 5 priming + 85 padding frames:
        // valid audio is raw frames [5, 15).
        decoder.trim_start_frames = 5;
        decoder.trim_end_raw = Some(15);
        decoder.skip_frames = 5;

        let mut collected: Vec<i32> = Vec::new();
        let mut buf = [0i32; 16];
        for _ in 0..100 {
            let n = decoder.next_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&buf[..n]);
        }
        let expected: Vec<i32> = samples[5..15].iter().map(|s| (*s as i32) << 16).collect();
        assert_eq!(collected, expected);
    }
}
