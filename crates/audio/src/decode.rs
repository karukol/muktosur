//! Symphonia-backed streaming decoding (symphonia 0.6 API).
//!
//! [`SymphoniaDecoder`] pulls packets, decodes to interleaved i32, and
//! serves caller-sized chunks. `probe_decode` is a thin wrapper used by
//! the Phase 0 spikes.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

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

struct ProbedStream {
    format: Box<dyn FormatReader>,
    track_id: u32,
    audio_params: symphonia::core::codecs::audio::AudioCodecParameters,
    info: StreamInfo,
    time_base: TimeBase,
    duration_frames: Option<u64>,
    opus_trim: (u64, Option<u64>),
}

fn probe_stream(
    source: Box<dyn MediaSource + Send>,
    extension: Option<&str>,
) -> Result<ProbedStream> {
    let mut format = probe_format(source, extension)?;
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

    #[allow(unused_mut)]
    let mut duration_frames = track
        .duration
        .map(|d| ts_to_frames(Timestamp::from(d.get() as i64), time_base, info.sample_rate));

    #[allow(unused_mut)]
    let mut opus_trim: (u64, Option<u64>) = (0, None);
    #[cfg(feature = "opus")]
    {
        use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
        if audio_params.codec == CODEC_ID_OPUS {
            if let Some(extra) = &audio_params.extra_data {
                if extra.len() >= 12 && &extra[0..8] == b"OpusHead" {
                    let preskip = u16::from_le_bytes([extra[10], extra[11]]) as u64;
                    opus_trim = (preskip, duration_frames);
                    if let Some(d) = duration_frames {
                        duration_frames = Some(d.saturating_sub(preskip));
                    }
                }
            }
        }
    }

    Ok(ProbedStream {
        format,
        track_id: track.id,
        audio_params,
        info,
        time_base,
        duration_frames,
        opus_trim,
    })
}

impl SymphoniaDecoder {
    fn is_aac(&self) -> bool {
        use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
        self.decoder.codec_params().codec == CODEC_ID_AAC
    }

    pub fn open(path: &Path) -> Result<Self> {
        let file: Box<dyn MediaSource + Send> = Box::new(File::open(path)?);
        let ext = path.extension().and_then(|e| e.to_str());
        let mut decoder = Self::open_source(file, ext)?;
        // MP3 ReplayGain lives in ID3 TXXX frames, which Symphonia's
        // MP3 demuxer does not surface; fill any gaps from the tags.
        if decoder.info.replaygain_track_db.is_none()
            || decoder.info.replaygain_album_db.is_none()
            || decoder.info.replaygain_peak.is_none()
        {
            if let Ok(mut f) = File::open(path) {
                let id3 = parse_id3(&mut f);
                if decoder.info.replaygain_track_db.is_none() {
                    decoder.info.replaygain_track_db = id3.rg_track_db;
                }
                if decoder.info.replaygain_album_db.is_none() {
                    decoder.info.replaygain_album_db = id3.rg_album_db;
                }
                if decoder.info.replaygain_peak.is_none() {
                    decoder.info.replaygain_peak = id3.rg_peak;
                }
            }
        }
        // AAC-in-MP4 priming/padding trim (Symphonia's MP4 demuxer parses
        // `elst` and discards it; `iTunSMPB` is unread — see PLAN.md).
        // Gate on AAC so lossless ALAC/FLAC in `.m4a` are never truncated.
        if is_mp4_extension(ext) && decoder.is_aac() {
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
        let Some(end_raw) = trim.priming_frames.checked_add(trim.total_frames) else {
            return;
        };
        if trim.total_frames == 0 {
            return;
        }
        self.trim_start_frames = trim.priming_frames;
        self.trim_end_raw = Some(end_raw);
        self.skip_frames = trim.priming_frames;
        self.raw_frames_decoded = 0;
        self.duration_frames = Some(trim.total_frames);
    }

    pub fn open_source(
        source: Box<dyn MediaSource + Send>,
        extension: Option<&str>,
    ) -> Result<Self> {
        let probed = probe_stream(source, extension)?;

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
        let decoder = registry.make_audio_decoder(&probed.audio_params, &dec_opts)?;

        Ok(Self {
            format: probed.format,
            decoder,
            track_id: probed.track_id,
            info: probed.info,
            pending: VecDeque::new(),
            scratch: Vec::new(),
            eof: false,
            time_base: probed.time_base,
            skip_frames: probed.opus_trim.0,
            trim_start_frames: probed.opus_trim.0,
            trim_end_raw: probed.opus_trim.1,
            raw_frames_decoded: 0,
            duration_frames: probed.duration_frames,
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
        // Caller targets are in trimmed (valid-audio) timeline; the raw
        // stream starts `trim_start_frames` earlier (AAC priming).
        let raw_target = target_frames
            .checked_add(self.trim_start_frames)
            .ok_or("seek target overflow")?;
        let ts = frames_to_ts(raw_target, self.time_base, self.info.sample_rate)
            .ok_or("seek timestamp overflow")?;
        let seeked = self.format.seek(
            SeekMode::Accurate,
            SeekTo::Timestamp {
                ts,
                track_id: self.track_id,
            },
        )?;
        self.pending.clear();
        self.eof = false;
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

fn probe_format(
    source: Box<dyn MediaSource + Send>,
    extension: Option<&str>,
) -> Result<Box<dyn FormatReader>> {
    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = extension {
        hint.with_extension(ext);
    }
    let mut probe = symphonia::core::formats::probe::Probe::new();
    symphonia::default::register_enabled_formats(&mut probe);
    #[cfg(feature = "wavpack")]
    probe.register_format_at_tier::<symphonia_codec_wavpack::WavPackReader>(
        symphonia::core::common::Tier::Fallback,
    );
    Ok(probe.probe(
        &hint,
        mss,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?)
}

pub fn read_cover_art(path: &Path) -> Result<Option<CoverArt>> {
    let mut format = {
        let file = Box::new(File::open(path)?);
        let ext = path.extension().and_then(|e| e.to_str());
        probe_format(file, ext)?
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
    // MP3 covers live in ID3 APIC frames (invisible to Symphonia).
    if let Ok(mut f) = File::open(path) {
        if let Some(cover) = parse_id3(&mut f).cover {
            return Ok(Some(cover));
        }
    }
    // Last resort via lofty (e.g. APIC inside a WAV `id3 ` chunk).
    if let Ok(tf) = lofty::read_from_path(path) {
        use lofty::file::TaggedFileExt;
        for tag in tf.tags() {
            if let Some(pic) = tag.pictures().first() {
                let data = pic.data().to_vec();
                if !data.is_empty() {
                    return Ok(Some(CoverArt {
                        mime: pic
                            .mime_type()
                            .map(|m| m.to_string())
                            .unwrap_or_else(|| "image/jpeg".to_string()),
                        data,
                    }));
                }
            }
        }
    }
    Ok(None)
}

/// Read display tags + stream info without instantiating an audio decoder.
pub fn read_metadata(path: &Path) -> Result<TrackMetadata> {
    let ext = path.extension().and_then(|e| e.to_str());
    let file: Box<dyn MediaSource + Send> = Box::new(File::open(path)?);
    let mut probed = probe_stream(file, ext)?;
    let (mut title, mut artist, mut album) = {
        let metadata = probed.format.metadata();
        read_tag_strings(&metadata)
    };
    let mut info = probed.info;
    let mut duration_frames = probed.duration_frames;

    {
        use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
        if is_mp4_extension(ext) && probed.audio_params.codec == CODEC_ID_AAC {
            if let Ok(mut f) = File::open(path) {
                if let Some(raw) = parse_mp4_trim(&mut f) {
                    let trim = resolve_trim(raw, info.sample_rate);
                    if trim.total_frames > 0 {
                        duration_frames = Some(trim.total_frames);
                    }
                }
            }
        }
    }

    // Fill any gaps from ID3v2/v1 or container tags via lofty (e.g. MP3 ID3 or WAV `id3 ` chunk).
    if title.is_none()
        || artist.is_none()
        || album.is_none()
        || info.replaygain_track_db.is_none()
        || info.replaygain_album_db.is_none()
        || info.replaygain_peak.is_none()
    {
        if let Ok(mut f) = File::open(path) {
            let id3 = parse_id3(&mut f);
            if title.is_none() {
                title = id3.title;
            }
            if artist.is_none() {
                artist = id3.artist;
            }
            if album.is_none() {
                album = id3.album;
            }
            if info.replaygain_track_db.is_none() {
                info.replaygain_track_db = id3.rg_track_db;
            }
            if info.replaygain_album_db.is_none() {
                info.replaygain_album_db = id3.rg_album_db;
            }
            if info.replaygain_peak.is_none() {
                info.replaygain_peak = id3.rg_peak;
            }
        }
        if title.is_none() || artist.is_none() || album.is_none() {
            if let Ok(tf) = lofty::read_from_path(path) {
                use lofty::file::TaggedFileExt;
                use lofty::tag::Accessor;
                // Fill each missing field from any tag (primary first):
                // fields can be split across e.g. an ID3 chunk and RIFF INFO.
                for tag in tf.tags() {
                    if title.is_none() {
                        title = tag
                            .title()
                            .map(|s| s.into_owned())
                            .filter(|s| !s.is_empty());
                    }
                    if artist.is_none() {
                        artist = tag
                            .artist()
                            .map(|s| s.into_owned())
                            .filter(|s| !s.is_empty());
                    }
                    if album.is_none() {
                        album = tag
                            .album()
                            .map(|s| s.into_owned())
                            .filter(|s| !s.is_empty());
                    }
                    if title.is_some() && artist.is_some() && album.is_some() {
                        break;
                    }
                }
            }
        }
    }

    Ok(TrackMetadata {
        title,
        artist,
        album,
        duration_frames,
        info,
    })
}

/// Editable display tags for [`write_metadata`]. Empty strings or `None`
/// remove the corresponding tag field; existing ReplayGain tags and embedded
/// cover art are preserved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagUpdate {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

/// Normalize one user-supplied tag field: strip control characters
/// (incl. NUL/newlines, which would corrupt some formats), trim, cap
/// length. Empty result means "remove the field".
fn sanitize_tag_field(value: Option<&str>) -> Option<String> {
    let cleaned: String = value?
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn apply_tag_update(tag: &mut lofty::tag::Tag, update: &TagUpdate) {
    use lofty::tag::Accessor;
    match sanitize_tag_field(update.title.as_deref()) {
        Some(v) => tag.set_title(v),
        None => tag.remove_title(),
    }
    match sanitize_tag_field(update.artist.as_deref()) {
        Some(v) => tag.set_artist(v),
        None => tag.remove_artist(),
    }
    match sanitize_tag_field(update.album.as_deref()) {
        Some(v) => tag.set_album(v),
        None => tag.remove_album(),
    }
}

/// Unique temporary path next to `path` (same directory, same extension,
/// so probers that rely on the extension still work; the rename back is
/// atomic on the same filesystem).
fn tag_temp_path(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "audio".to_string());
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let tmp_name = format!(
        ".{file_name}.muktosur-tmp-{}-{stamp}-{seq}{ext}",
        std::process::id()
    );
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Persist updated display tags to `path`, preserving unrelated tags,
/// ReplayGain fields, and embedded cover art.
///
/// The edit is applied to a temporary copy in the same directory which is
/// fsynced and atomically renamed over the original, so a crash, OOM or
/// disk-full mid-write can never truncate the user's audio file. The
/// update is applied to *every* tag set present (ID3v2, ID3v1, APE, RIFF
/// INFO, …) so cleared values cannot resurrect from a secondary tag.
/// Note: renaming replaces a symlink at `path` itself rather than
/// following it to its target.
pub fn write_metadata(path: &Path, update: &TagUpdate) -> Result<()> {
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::probe::Probe;
    use lofty::tag::Tag;

    let sets_any_field = sanitize_tag_field(update.title.as_deref()).is_some()
        || sanitize_tag_field(update.artist.as_deref()).is_some()
        || sanitize_tag_field(update.album.as_deref()).is_some();

    // Probe read-only first: a pure-removal update against a file with no
    // tags at all is a no-op and must not touch the file.
    let existing_types: Vec<lofty::tag::TagType> = {
        let probed = Probe::open(path)?.guess_file_type()?.read()?;
        if !sets_any_field && probed.tags().is_empty() {
            return Ok(());
        }
        let mut types: Vec<lofty::tag::TagType> = Vec::new();
        for tag in probed.tags() {
            let ty = tag.tag_type();
            if !types.contains(&ty) {
                types.push(ty);
            }
        }
        types
    };

    let permissions = std::fs::metadata(path)?.permissions();
    let tmp_path = tag_temp_path(path);
    let result = (|| -> Result<()> {
        {
            let mut src = File::open(path)?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut dst = opts.open(&tmp_path)?;
            std::io::copy(&mut src, &mut dst)?;
        }
        let mut tagged_file = Probe::open(&tmp_path)?.guess_file_type()?.read()?;
        if sets_any_field && tagged_file.primary_tag().is_none() {
            let primary_type = tagged_file.primary_tag_type();
            tagged_file.insert_tag(Tag::new(primary_type));
        }
        // Apply to the primary tag and every secondary tag type present.
        let mut types = existing_types;
        let primary_type = tagged_file.primary_tag_type();
        if !types.contains(&primary_type) {
            types.push(primary_type);
        }
        for ty in types {
            if let Some(tag) = tagged_file.tag_mut(ty) {
                apply_tag_update(tag, update);
            }
        }
        tagged_file.save_to_path(&tmp_path, WriteOptions::default())?;

        // Durable, atomic replacement of the original (permissions synced before rename).
        std::fs::set_permissions(&tmp_path, permissions)?;
        let tmp_file = std::fs::OpenOptions::new().write(true).open(&tmp_path)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        std::fs::rename(&tmp_path, path)?;
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if let Ok(dir_file) = File::open(dir) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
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

fn is_mp4_extension(ext: Option<&str>) -> bool {
    ext.is_some_and(|e| {
        e.eq_ignore_ascii_case("m4a")
            || e.eq_ignore_ascii_case("mp4")
            || e.eq_ignore_ascii_case("m4b")
    })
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
                    u64::try_from(v as u128 * sample_rate as u128 / timescale as u128)
                        .unwrap_or(u64::MAX)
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
struct Mp4TrackScan {
    handler: Option<[u8; 4]>,
    media_timescale: u64,
    elst: Option<(u64, i64)>,
}

#[derive(Default)]
struct Mp4Scan {
    movie_timescale: u64,
    /// First `soun` track's `(media_timescale, elst)`.
    audio_media_timescale: u64,
    audio_elst: Option<(u64, i64)>,
    /// Fallback for synthetic/minimal `trak` boxes without an `hdlr` box.
    untyped_media_timescale: u64,
    untyped_elst: Option<(u64, i64)>,
    /// Active `trak` being walked; committed on exit.
    current_track: Option<Mp4TrackScan>,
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
    let (elst, media_ts) = if scan.audio_elst.is_some() {
        (scan.audio_elst, scan.audio_media_timescale)
    } else {
        (scan.untyped_elst, scan.untyped_media_timescale)
    };
    if let Some((segment_duration, media_time)) = elst {
        if segment_duration > 0 && scan.movie_timescale > 0 && media_ts > 0 && media_time >= 0 {
            return Some(RawMp4Trim::Elst {
                segment_duration,
                media_time: media_time as u64,
                movie_timescale: scan.movie_timescale,
                media_timescale: media_ts,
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
    while end.saturating_sub(pos) >= 8 {
        r.seek(SeekFrom::Start(pos))?;
        let mut hdr = [0u8; 8];
        r.read_exact(&mut hdr)?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (size, header): (u64, u64) = match size32 {
            0 => (end - pos, 8),
            1 => {
                if end.saturating_sub(pos) < 16 {
                    break;
                }
                let mut b = [0u8; 8];
                r.read_exact(&mut b)?;
                (u64::from_be_bytes(b), 16)
            }
            s => (s as u64, 8),
        };
        if size < header || size > end - pos {
            break;
        }
        let payload = pos + header;
        let payload_end = pos + size;
        match &typ {
            b"moov" => {
                scan.moov_range = Some((payload, payload_end - payload));
                walk_boxes(r, payload, payload_end, depth + 1, scan)?;
            }
            b"trak" => {
                let prev = scan.current_track.replace(Mp4TrackScan::default());
                walk_boxes(r, payload, payload_end, depth + 1, scan)?;
                if let Some(tr) = scan.current_track.take() {
                    match tr.handler {
                        Some(h) if h == *b"soun" => {
                            if scan.audio_elst.is_none() {
                                scan.audio_media_timescale = tr.media_timescale;
                                scan.audio_elst = tr.elst;
                            }
                        }
                        None => {
                            if scan.untyped_elst.is_none() {
                                scan.untyped_media_timescale = tr.media_timescale;
                                scan.untyped_elst = tr.elst;
                            }
                        }
                        Some(_) => {}
                    }
                }
                scan.current_track = prev;
            }
            b"mdia" | b"minf" | b"stbl" | b"edts" | b"udta" => {
                walk_boxes(r, payload, payload_end, depth + 1, scan)?;
            }
            b"meta" => {
                if payload_end.saturating_sub(payload) >= 4 {
                    walk_boxes(r, payload + 4, payload_end, depth + 1, scan)?;
                }
            }
            b"mvhd" => {
                if scan.movie_timescale == 0 {
                    scan.movie_timescale = read_timescale(r, payload, payload_end)?;
                }
            }
            b"hdlr" => {
                if let Some(tr) = scan.current_track.as_mut() {
                    if tr.handler.is_none() {
                        tr.handler = read_hdlr_type(r, payload, payload_end)?;
                    }
                }
            }
            b"mdhd" => {
                if let Some(tr) = scan.current_track.as_mut() {
                    if tr.media_timescale == 0 {
                        tr.media_timescale = read_timescale(r, payload, payload_end)?;
                    }
                }
            }
            b"elst" => {
                if let Some(tr) = scan.current_track.as_mut() {
                    if tr.elst.is_none() {
                        tr.elst = read_elst(r, payload, payload_end)?;
                    }
                }
            }
            _ => {}
        }
        pos = payload_end;
    }
    Ok(())
}

fn read_hdlr_type<R: Read + Seek>(
    r: &mut R,
    payload: u64,
    end: u64,
) -> std::io::Result<Option<[u8; 4]>> {
    // FullBox: version(1)+flags(3)+pre_defined(4)+handler_type(4) = 12 bytes
    if end.saturating_sub(payload) < 12 {
        return Ok(None);
    }
    let mut buf = [0u8; 12];
    r.seek(SeekFrom::Start(payload))?;
    r.read_exact(&mut buf)?;
    Ok(Some([buf[8], buf[9], buf[10], buf[11]]))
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
    if end.saturating_sub(payload) < 8 {
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    r.seek(SeekFrom::Start(payload))?;
    r.read_exact(&mut hdr)?;
    let version = hdr[0];
    if version > 1 {
        return Ok(None);
    }
    let count = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    let entry_size: u64 = if version == 1 { 20 } else { 12 };
    for i in 0..count {
        let Some(entry_off) = i.checked_mul(entry_size) else {
            break;
        };
        let Some(off) = payload.checked_add(8).and_then(|b| b.checked_add(entry_off)) else {
            break;
        };
        if entry_size > end.saturating_sub(off) {
            break;
        }
        let mut e = [0u8; 20];
        let slice = &mut e[..entry_size as usize];
        r.seek(SeekFrom::Start(off))?;
        r.read_exact(slice)?;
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

/// Locate an authentic iTunes `----` freeform atom (`name` == `iTunSMPB`)
/// inside `moov` payload bytes and parse its `data` payload strictly.
fn find_itunsmpb(bytes: &[u8]) -> Option<(u64, u64)> {
    find_itunsmpb_in(bytes, 0)
}

fn find_itunsmpb_in(bytes: &[u8], depth: u32) -> Option<(u64, u64)> {
    if depth > 8 {
        return None;
    }
    let mut pos = 0usize;
    while bytes.len().saturating_sub(pos) >= 8 {
        let size32 = u32::from_be_bytes([
            bytes[pos],
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
        ]);
        let typ = [bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]];
        let (size, header): (usize, usize) = match size32 {
            0 => (bytes.len() - pos, 8),
            1 => {
                if bytes.len().saturating_sub(pos) < 16 {
                    break;
                }
                let s = u64::from_be_bytes([
                    bytes[pos + 8],
                    bytes[pos + 9],
                    bytes[pos + 10],
                    bytes[pos + 11],
                    bytes[pos + 12],
                    bytes[pos + 13],
                    bytes[pos + 14],
                    bytes[pos + 15],
                ]);
                (usize::try_from(s).ok()?, 16)
            }
            s => (s as usize, 8),
        };
        if size < header || size > bytes.len() - pos {
            break;
        }
        let payload = &bytes[pos + header..pos + size];
        match &typ {
            b"----" => {
                if let Some(res) = parse_freeform_itunsmpb(payload) {
                    return Some(res);
                }
            }
            b"udta" | b"ilst" => {
                if let Some(res) = find_itunsmpb_in(payload, depth + 1) {
                    return Some(res);
                }
            }
            b"meta" if payload.len() >= 4 => {
                if let Some(res) = find_itunsmpb_in(&payload[4..], depth + 1) {
                    return Some(res);
                }
            }
            _ => {}
        }
        pos += size;
    }
    None
}

fn parse_freeform_itunsmpb(payload: &[u8]) -> Option<(u64, u64)> {
    let mut name_ok = false;
    let mut data_val: Option<&[u8]> = None;
    let mut pos = 0usize;
    while payload.len().saturating_sub(pos) >= 8 {
        let size = u32::from_be_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]) as usize;
        let typ = [
            payload[pos + 4],
            payload[pos + 5],
            payload[pos + 6],
            payload[pos + 7],
        ];
        if size < 8 || size > payload.len() - pos {
            break;
        }
        let body = &payload[pos + 8..pos + size];
        match &typ {
            b"name" if body.len() >= 4 => {
                if &body[4..] == b"iTunSMPB" {
                    name_ok = true;
                }
            }
            b"data" if body.len() >= 8 => {
                data_val = Some(&body[8..]);
            }
            _ => {}
        }
        pos += size;
    }
    if !name_ok {
        return None;
    }
    let text = std::str::from_utf8(data_val?).ok()?;
    let tokens: Vec<&str> = text.split_ascii_whitespace().collect();
    if tokens.len() < 4 || tokens[0] != "00000000" {
        return None;
    }
    let priming = u64::from_str_radix(tokens[1], 16).ok()?;
    let total = u64::from_str_radix(tokens[3], 16).ok()?;
    if priming < 1_000_000 && total > 0 && total < 1_000_000_000_000 {
        Some((priming, total))
    } else {
        None
    }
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
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite()),
                MetaValue::Float(f) if f.is_finite() => Some(*f),
                MetaValue::UnsignedInt(u) => Some(*u as f64),
                MetaValue::SignedInt(i) => Some(*i as f64),
                _ => None,
            };
            match tag.raw.key.to_ascii_lowercase().as_str() {
                "replaygain_track_gain" => track = value,
                "replaygain_album_gain" => album = value,
                "replaygain_track_peak" | "replaygain_album_peak" if peak.is_none() => {
                    peak = value.filter(|&p| p > 0.0);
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

/// Convert sample frames to a timestamp in `time_base` units.
/// ts = frames × denom / (numer × sample_rate).
fn frames_to_ts(frames: u64, time_base: TimeBase, sample_rate: u32) -> Option<Timestamp> {
    if sample_rate == 0 {
        return i64::try_from(frames).ok().map(Timestamp::from);
    }
    let denom = i128::from(time_base.denom.get());
    let numer = i128::from(time_base.numer.get());
    let sr = i128::from(sample_rate);
    let ts = i128::from(frames).checked_mul(denom)? / numer.checked_mul(sr)?;
    i64::try_from(ts).ok().map(Timestamp::from)
}

/// Tags parsed from an ID3v2 header, with an ID3v1 trailer fallback.
/// Symphonia's MP3 demuxer produces no metadata revisions at all, so
/// MP3 display tags, ReplayGain (TXXX) and APIC covers come from here.
#[derive(Debug, Default, Clone)]
struct Id3Tags {
    title: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
    album: Option<String>,
    cover: Option<CoverArt>,
    cover_pic_type: u8,
    rg_track_db: Option<f64>,
    rg_album_db: Option<f64>,
    rg_peak: Option<f64>,
}

fn id3_synchsafe(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .fold(0usize, |acc, &b| (acc << 7) | (b & 0x7f) as usize)
}

fn id3_decode_text(encoding: u8, bytes: &[u8]) -> String {
    match encoding {
        0 => bytes.iter().map(|&b| b as char).collect(),
        1 => {
            // UTF-16 with BOM; without a BOM, big-endian per spec.
            let (le, rest) = match bytes {
                [0xff, 0xfe, rest @ ..] => (true, rest),
                [0xfe, 0xff, rest @ ..] => (false, rest),
                _ => (false, bytes),
            };
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| {
                    if le {
                        u16::from_le_bytes(*c)
                    } else {
                        u16::from_be_bytes(*c)
                    }
                })
                .collect();
            String::from_utf16_lossy(&units)
        }
        2 => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn id3_clean_text(s: &str) -> Option<String> {
    let first = s.split('\0').next().unwrap_or("");
    let trimmed = first.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_id3_number(s: &str) -> Option<f64> {
    s.trim()
        .to_ascii_lowercase()
        .trim_end_matches("db")
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

fn id3_deunsync(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        out.push(data[i]);
        if data[i] == 0xff && i + 1 < data.len() && data[i + 1] == 0x00 {
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

fn parse_apic(payload: &[u8]) -> Option<(u8, CoverArt)> {
    let encoding = *payload.first()?;
    let rest = &payload[1..];
    let mime_end = rest.iter().position(|&b| b == 0)?;
    let mime = String::from_utf8_lossy(&rest[..mime_end]).into_owned();
    let rest = &rest[mime_end + 1..];
    let pic_type = *rest.first()?;
    let rest = &rest[1..];
    // Description is terminated in the text encoding (single NUL for
    // latin1/UTF-8, double NUL aligned to code units for UTF-16).
    let data_start = if encoding == 1 || encoding == 2 {
        let mut i = 0;
        let mut found = None;
        while i + 1 < rest.len() {
            if rest[i] == 0 && rest[i + 1] == 0 {
                found = Some(i + 2);
                break;
            }
            i += 2;
        }
        found?
    } else {
        let p = rest.iter().position(|&b| b == 0)?;
        p + 1
    };
    let data = &rest[data_start..];
    if data.is_empty() {
        return None;
    }
    Some((
        pic_type,
        CoverArt {
            mime: if mime.is_empty() {
                "image/jpeg".to_string()
            } else {
                mime
            },
            data: data.to_vec(),
        },
    ))
}

fn apply_id3_frame(id: &str, payload: &[u8], tags: &mut Id3Tags) {
    if payload.is_empty() {
        return;
    }
    let text = |payload: &[u8]| id3_decode_text(payload[0], &payload[1..]);
    match id {
        "TIT2" | "TT2" if tags.title.is_none() => tags.title = id3_clean_text(&text(payload)),
        "TPE1" | "TP1" if tags.artist.is_none() => tags.artist = id3_clean_text(&text(payload)),
        "TPE2" | "TP2" if tags.album_artist.is_none() => {
            tags.album_artist = id3_clean_text(&text(payload))
        }
        "TALB" | "TAL" if tags.album.is_none() => tags.album = id3_clean_text(&text(payload)),
        "TXXX" => {
            // Split raw bytes BEFORE decoding so UTF-16 frames with per-field BOMs
            // don't leave a leading U+FEFF on the value (breaking ReplayGain parse).
            let enc = payload[0];
            let body = &payload[1..];
            let split = match enc {
                1 | 2 => body
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .position(|pair| *pair == [0, 0])
                    .map(|i| (&body[..i * 2], &body[i * 2 + 2..])),
                _ => body
                    .iter()
                    .position(|&b| b == 0)
                    .map(|i| (&body[..i], &body[i + 1..])),
            };
            if let Some((desc_raw, val_raw)) = split {
                let desc = id3_decode_text(enc, desc_raw);
                let val_full = id3_decode_text(enc, val_raw);
                let value = val_full.split('\0').next().unwrap_or("");
                match desc.trim().to_ascii_lowercase().as_str() {
                    "replaygain_track_gain" => tags.rg_track_db = parse_id3_number(value),
                    "replaygain_album_gain" => tags.rg_album_db = parse_id3_number(value),
                    "replaygain_track_peak" | "replaygain_album_peak" if tags.rg_peak.is_none() => {
                        tags.rg_peak = parse_id3_number(value).filter(|&p| p > 0.0)
                    }
                    _ => {}
                }
            }
        }
        "APIC" => {
            if let Some((pic_type, cover)) = parse_apic(payload) {
                // Prefer the first front-cover (type 3) image.
                if tags.cover.is_none() || (pic_type == 3 && tags.cover_pic_type != 3) {
                    tags.cover = Some(cover);
                    tags.cover_pic_type = pic_type;
                }
            }
        }
        _ => {}
    }
}

fn parse_id3_frames(version: u8, body: &[u8], tags: &mut Id3Tags) {
    let mut pos = 0usize;
    while pos < body.len() {
        if body[pos] == 0 {
            break; // padding
        }
        let (id, size, header_len, frame_flags2) = if version == 2 {
            if pos + 6 > body.len() {
                break;
            }
            let id = String::from_utf8_lossy(&body[pos..pos + 3]).into_owned();
            let size = ((body[pos + 3] as usize) << 16)
                | ((body[pos + 4] as usize) << 8)
                | body[pos + 5] as usize;
            (id, size, 6, 0u8)
        } else if version >= 4 {
            if pos + 10 > body.len() {
                break;
            }
            let id = String::from_utf8_lossy(&body[pos..pos + 4]).into_owned();
            let size = id3_synchsafe(&body[pos + 4..pos + 8]);
            (id, size, 10, body[pos + 9])
        } else {
            if pos + 10 > body.len() {
                break;
            }
            let id = String::from_utf8_lossy(&body[pos..pos + 4]).into_owned();
            let size = u32::from_be_bytes(body[pos + 4..pos + 8].try_into().unwrap()) as usize;
            (id, size, 10, 0u8)
        };
        let start = pos + header_len;
        if start > body.len() {
            break;
        }
        let end = start.saturating_add(size).min(body.len());
        // Skip compressed or encrypted frames (unhandled; would feed garbage).
        let skip = if version >= 4 {
            (frame_flags2 & 0x0C) != 0
        } else if version == 3 {
            (body[pos + 9] & 0xC0) != 0
        } else {
            false
        };
        if !skip {
            let mut frame_start = start;
            if version >= 4 {
                if (frame_flags2 & 0x40) != 0 && frame_start < end {
                    // Grouping identity byte precedes payload.
                    frame_start += 1;
                }
                if (frame_flags2 & 0x01) != 0 && frame_start + 4 <= end {
                    // Data Length Indicator precedes the frame payload.
                    frame_start += 4;
                }
            }
            if version >= 4 && (frame_flags2 & 0x02) != 0 {
                let deunsynced = id3_deunsync(&body[frame_start..end]);
                apply_id3_frame(&id, &deunsynced, tags);
            } else {
                apply_id3_frame(&id, &body[frame_start..end], tags);
            }
        }
        pos = start.saturating_add(size);
        if pos > body.len() {
            break;
        }
    }
}

const MAX_ID3_TAG_BYTES: usize = 32 * 1024 * 1024;

fn parse_id3<R: Read + Seek>(reader: &mut R) -> Id3Tags {
    let mut tags = Id3Tags::default();
    if let Ok(file_len) = reader.seek(SeekFrom::End(0)) {
        if reader.seek(SeekFrom::Start(0)).is_ok() {
            let mut header = [0u8; 10];
            if reader.read_exact(&mut header).is_ok() && &header[0..3] == b"ID3" {
                let version = header[3];
                let flags = header[5];
                let tag_size = id3_synchsafe(&header[6..10]);
                if tag_size <= MAX_ID3_TAG_BYTES && (tag_size as u64) <= file_len.saturating_sub(10)
                {
                    let mut body = vec![0u8; tag_size];
                    if reader.read_exact(&mut body).is_ok() {
                        // In ID3v2.4, tag flag 0x80 signals per-frame unsync (handled in
                        // parse_id3_frames); only deunsync the whole body for v2.2/v2.3.
                        if version < 4 && (flags & 0x80) != 0 {
                            body = id3_deunsync(&body);
                        }
                        let mut pos = 0usize;
                        if flags & 0x40 != 0 && body.len() >= 4 {
                            // Extended header precedes the frames.
                            pos = if version >= 4 {
                                id3_synchsafe(&body[0..4])
                            } else {
                                4 + u32::from_be_bytes(body[0..4].try_into().unwrap()) as usize
                            };
                        }
                        if pos < body.len() {
                            parse_id3_frames(version, &body[pos..], &mut tags);
                        }
                    }
                }
            }
        }
    }
    if tags.artist.is_none() {
        tags.artist = tags.album_artist.take();
    }
    // ID3v1 trailer fallback for any text field still missing.
    if tags.title.is_none() || tags.artist.is_none() || tags.album.is_none() {
        if let Ok(len) = reader.seek(SeekFrom::End(0)) {
            if len >= 128 {
                let mut trailer = [0u8; 128];
                if reader.seek(SeekFrom::End(-128)).is_ok()
                    && reader.read_exact(&mut trailer).is_ok()
                    && &trailer[0..3] == b"TAG"
                {
                    let field = |slice: &[u8]| -> Option<String> {
                        let s: String = slice.iter().map(|&b| b as char).collect();
                        let s = s.trim_end_matches(['\0', ' ']).trim();
                        (!s.is_empty()).then(|| s.to_string())
                    };
                    if tags.title.is_none() {
                        tags.title = field(&trailer[3..33]);
                    }
                    if tags.artist.is_none() {
                        tags.artist = field(&trailer[33..63]);
                    }
                    if tags.album.is_none() {
                        tags.album = field(&trailer[63..93]);
                    }
                }
            }
        }
    }
    tags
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

    fn id3_frame_v23(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(id);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(payload);
        out
    }

    fn id3_tag_v23(frames: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = frames.concat();
        let mut out = Vec::new();
        out.extend_from_slice(b"ID3");
        out.extend_from_slice(&[3, 0, 0]);
        // Synchsafe size.
        let size = body.len() as u32;
        out.extend_from_slice(&[
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ]);
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn id3v23_text_and_replaygain() {
        let mut frames = Vec::new();
        frames.push(id3_frame_v23(b"TIT2", &[3, b'S', b'o', b'n', b'g']));
        frames.push(id3_frame_v23(
            b"TPE2",
            &[3, b'A', b'l', b'b', b'u', b'm', b' ', b'A', b'r', b't'],
        ));
        frames.push(id3_frame_v23(
            b"TALB",
            &[3, b'M', b'y', b' ', b'A', b'l', b'b', b'u', b'm'],
        ));
        let mut txxx = vec![3u8];
        txxx.extend_from_slice(b"REPLAYGAIN_TRACK_GAIN\0-3.25 dB");
        frames.push(id3_frame_v23(b"TXXX", &txxx));
        let mut apic = vec![3u8];
        apic.extend_from_slice(b"image/png\0");
        apic.push(3); // front cover
        apic.push(0); // empty description
        apic.extend_from_slice(&[0x89, b'P', b'N', b'G']);
        frames.push(id3_frame_v23(b"APIC", &apic));

        let bytes = id3_tag_v23(&frames);
        let tags = parse_id3(&mut Cursor::new(bytes));
        assert_eq!(tags.title.as_deref(), Some("Song"));
        assert_eq!(tags.artist.as_deref(), Some("Album Art"));
        assert_eq!(tags.album.as_deref(), Some("My Album"));
        assert_eq!(tags.rg_track_db, Some(-3.25));
        let cover = tags.cover.expect("APIC cover");
        assert_eq!(cover.mime, "image/png");
        assert_eq!(cover.data, vec![0x89, b'P', b'N', b'G']);
    }

    #[test]
    fn id3v23_utf16le_text() {
        // UTF-16LE with BOM for "Björk".
        let mut payload = vec![1u8, 0xff, 0xfe];
        for u in "Björk".encode_utf16() {
            payload.extend_from_slice(&u.to_le_bytes());
        }
        let bytes = id3_tag_v23(&[id3_frame_v23(b"TPE1", &payload)]);
        let tags = parse_id3(&mut Cursor::new(bytes));
        assert_eq!(tags.artist.as_deref(), Some("Björk"));
    }

    #[test]
    fn id3v1_fallback() {
        let mut bytes = vec![0xff, 0xfb, 0x90, 0x00]; // fake MPEG frame start
        let mut trailer = vec![0u8; 128];
        trailer[0..3].copy_from_slice(b"TAG");
        let put = |dst: &mut [u8], s: &[u8]| dst[..s.len()].copy_from_slice(s);
        put(&mut trailer[3..33], b"Old Title");
        put(&mut trailer[33..63], b"Old Artist");
        put(&mut trailer[63..93], b"Old Album");
        bytes.extend_from_slice(&trailer);
        let tags = parse_id3(&mut Cursor::new(bytes));
        assert_eq!(tags.title.as_deref(), Some("Old Title"));
        assert_eq!(tags.artist.as_deref(), Some("Old Artist"));
        assert_eq!(tags.album.as_deref(), Some("Old Album"));
    }

    #[test]
    fn id3_no_tags_is_empty() {
        let tags = parse_id3(&mut Cursor::new(vec![0xff, 0xfb, 0x90, 0x00, 1, 2, 3]));
        assert!(tags.title.is_none() && tags.artist.is_none() && tags.album.is_none());
        assert!(tags.cover.is_none());
    }

    #[test]
    fn id3_corrupt_oversized_header_does_not_oom() {
        // Synchsafe 0x7f7f7f7f = 256 MiB - 1 on a 10-byte file.
        let bytes = vec![b'I', b'D', b'3', 3, 0, 0, 0x7f, 0x7f, 0x7f, 0x7f];
        let tags = parse_id3(&mut Cursor::new(bytes));
        assert!(tags.title.is_none() && tags.cover.is_none());
    }

    #[test]
    fn write_metadata_roundtrips_wav_tags() {
        let mut wav = Vec::new();
        let data = vec![0u8; 4096];
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);

        let path =
            std::env::temp_dir().join(format!("muktosur-tag-test-{}.wav", std::process::id()));
        std::fs::write(&path, &wav).unwrap();

        write_metadata(
            &path,
            &TagUpdate {
                title: Some("Edited Title".to_string()),
                artist: Some("Edited Artist".to_string()),
                album: Some("Edited Album".to_string()),
            },
        )
        .unwrap();
        let meta = read_metadata(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Edited Title"));
        assert_eq!(meta.artist.as_deref(), Some("Edited Artist"));
        assert_eq!(meta.album.as_deref(), Some("Edited Album"));

        // Removing a field clears it cleanly on re-read.
        write_metadata(
            &path,
            &TagUpdate {
                title: Some("Kept Title".to_string()),
                artist: None,
                album: Some(String::new()),
            },
        )
        .unwrap();
        let meta2 = read_metadata(&path).unwrap();
        assert_eq!(meta2.title.as_deref(), Some("Kept Title"));
        assert_eq!(meta2.artist, None);
        assert_eq!(meta2.album, None);
        std::fs::remove_file(&path).ok();
    }

    fn minimal_wav_bytes() -> Vec<u8> {
        let data = vec![0u8; 4096];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        wav
    }

    #[test]
    fn write_metadata_clears_secondary_tags() {
        use lofty::config::WriteOptions;
        use lofty::file::{AudioFile, TaggedFileExt};
        use lofty::probe::Probe;
        use lofty::tag::{Accessor, Tag, TagType};

        let path =
            std::env::temp_dir().join(format!("muktosur-tag-secondary-{}.wav", std::process::id()));
        std::fs::write(&path, minimal_wav_bytes()).unwrap();

        // Seed both a RIFF INFO tag and an ID3v2 tag with stale values.
        let mut tf = Probe::open(&path)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        for ty in [TagType::RiffInfo, TagType::Id3v2] {
            let mut tag = Tag::new(ty);
            tag.set_title("OldTitle".to_string());
            tag.set_artist("OldArtist".to_string());
            tag.set_album("OldAlbum".to_string());
            tf.insert_tag(tag);
        }
        tf.save_to_path(&path, WriteOptions::default()).unwrap();

        // Clearing all fields must clear every tag set, or the values
        // resurrect from the secondary tag on re-read.
        write_metadata(&path, &TagUpdate::default()).unwrap();
        let tf2 = lofty::read_from_path(&path).unwrap();
        for tag in tf2.tags() {
            assert_eq!(tag.title(), None, "stale title in {:?}", tag.tag_type());
            assert_eq!(tag.artist(), None, "stale artist in {:?}", tag.tag_type());
            assert_eq!(tag.album(), None, "stale album in {:?}", tag.tag_type());
        }
        let meta = read_metadata(&path).unwrap();
        assert_eq!(meta.title, None);
        assert_eq!(meta.artist, None);
        assert_eq!(meta.album, None);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn write_metadata_failure_leaves_original_untouched() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("muktosur-tag-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.wav");
        std::fs::write(&path, minimal_wav_bytes()).unwrap();
        write_metadata(
            &path,
            &TagUpdate {
                title: Some("Before".to_string()),
                artist: Some("Artist".to_string()),
                album: None,
            },
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();

        // Make the directory read-only so the temp copy cannot be created:
        // the write must fail and the original bytes must be untouched.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = write_metadata(
            &path,
            &TagUpdate {
                title: Some("After".to_string()),
                artist: None,
                album: None,
            },
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err(), "write into read-only dir must fail");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let meta = read_metadata(&path).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Before"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[ignore = "needs ffmpeg binary"]
    fn write_metadata_preserves_flac_cover_art_and_replaygain() {
        let dir = std::env::temp_dir().join(format!("muktosur-tag-flac-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("cover.png");
        let flac = dir.join("track.flac");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=teal:s=16x16",
                "-frames:v",
                "1",
            ])
            .arg(&png)
            .output()
            .expect("ffmpeg present");
        assert!(status.status.success());
        let status2 = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.2",
                "-i",
            ])
            .arg(&png)
            .args([
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-c:v",
                "copy",
                "-disposition:v",
                "attached_pic",
                "-metadata",
                "REPLAYGAIN_TRACK_GAIN=-5.5 dB",
            ])
            .arg(&flac)
            .output()
            .expect("ffmpeg flac");
        assert!(status2.status.success());

        write_metadata(
            &flac,
            &TagUpdate {
                title: Some("New FLAC Title".to_string()),
                artist: Some("New FLAC Artist".to_string()),
                album: Some("New FLAC Album".to_string()),
            },
        )
        .unwrap();

        let meta = read_metadata(&flac).unwrap();
        assert_eq!(meta.title.as_deref(), Some("New FLAC Title"));
        assert_eq!(meta.artist.as_deref(), Some("New FLAC Artist"));
        assert_eq!(meta.album.as_deref(), Some("New FLAC Album"));
        assert!((meta.info.replaygain_track_db.unwrap() - (-5.5)).abs() < 0.01);
        let art = read_cover_art(&flac).unwrap().expect("cover art preserved");
        assert!(!art.data.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parse_id3_number_rejects_non_finite() {
        assert_eq!(parse_id3_number("NaN"), None);
        assert_eq!(parse_id3_number("NaN dB"), None);
        assert_eq!(parse_id3_number("inf"), None);
        assert_eq!(parse_id3_number("-inf dB"), None);
        assert_eq!(parse_id3_number("infinity"), None);
        assert_eq!(parse_id3_number("-3.5 dB"), Some(-3.5));
        assert_eq!(parse_id3_number("0.987"), Some(0.987));
    }

    #[test]
    fn frames_to_ts_converts_non_sample_rate_time_base() {
        // HE-AAC style: 24 kHz mdhd timescale with 48 kHz decoded output.
        let tb = TimeBase::try_from_recip(24_000).unwrap();
        let ts = frames_to_ts(48_000, tb, 48_000).unwrap();
        assert_eq!(ts.get(), 24_000);
        assert_eq!(ts_to_frames(ts, tb, 48_000), 48_000);

        // Remuxed MP4 with 1000 Hz timescale.
        let tb_ms = TimeBase::try_from_recip(1_000).unwrap();
        assert_eq!(frames_to_ts(96_000, tb_ms, 48_000).unwrap().get(), 2_000);
    }

    #[test]
    fn mp4_walk_boxes_handles_malformed_64bit_size_without_overflow() {
        let mut bytes = Vec::new();
        // Box with size32 == 1 and largesize == u64::MAX
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(b"moov");
        bytes.extend_from_slice(&u64::MAX.to_be_bytes());
        let mut cur = std::io::Cursor::new(bytes);
        assert!(parse_mp4_trim(&mut cur).is_none());
    }

    #[test]
    fn mp4_walk_boxes_prefers_soun_track_over_preceding_vide_track() {
        fn box_wrap(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(typ);
            out.extend_from_slice(payload);
            out
        }
        fn fullbox_timescale(version: u8, timescale: u32) -> Vec<u8> {
            let mut b = vec![0u8; if version == 1 { 24 } else { 16 }];
            b[0] = version;
            let off = if version == 1 { 20 } else { 12 };
            b[off..off + 4].copy_from_slice(&timescale.to_be_bytes());
            b
        }
        fn hdlr(typ: &[u8; 4]) -> Vec<u8> {
            let mut b = vec![0u8; 12];
            b[8..12].copy_from_slice(typ);
            b
        }
        fn elst(seg: u32, media: i32) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&0u32.to_be_bytes()); // version + flags
            b.extend_from_slice(&1u32.to_be_bytes()); // count
            b.extend_from_slice(&seg.to_be_bytes());
            b.extend_from_slice(&media.to_be_bytes());
            b.extend_from_slice(&1u16.to_be_bytes()); // media_rate
            b.extend_from_slice(&0u16.to_be_bytes());
            b
        }
        let vide_trak = [
            box_wrap(b"hdlr", &hdlr(b"vide")),
            box_wrap(b"mdhd", &fullbox_timescale(0, 90_000)),
            box_wrap(b"edts", &box_wrap(b"elst", &elst(500, 3_000))),
        ]
        .concat();
        let soun_trak = [
            box_wrap(b"hdlr", &hdlr(b"soun")),
            box_wrap(b"mdhd", &fullbox_timescale(0, 48_000)),
            box_wrap(b"edts", &box_wrap(b"elst", &elst(1_000, 1_024))),
        ]
        .concat();
        let moov = [
            box_wrap(b"mvhd", &fullbox_timescale(0, 1_000)),
            box_wrap(b"trak", &vide_trak),
            box_wrap(b"trak", &soun_trak),
        ]
        .concat();
        let file = box_wrap(b"moov", &moov);
        let mut cur = std::io::Cursor::new(file);
        assert_eq!(
            parse_mp4_trim(&mut cur),
            Some(RawMp4Trim::Elst {
                segment_duration: 1_000,
                media_time: 1_024,
                movie_timescale: 1_000,
                media_timescale: 48_000,
            })
        );
    }

    #[test]
    fn find_itunsmpb_requires_freeform_atom_and_zero_header() {
        // Fake text containing iTunSMPB + 4 hex runs outside a ---- atom must fail.
        let fake = b"comment: iTunSMPB 00000000 00000840 000001c0 0000000000010000";
        assert_eq!(find_itunsmpb(fake), None);

        fn box_wrap(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(typ);
            out.extend_from_slice(payload);
            out
        }
        let name = box_wrap(b"name", &[b"\0\0\0\0".as_slice(), b"iTunSMPB"].concat());
        let data = box_wrap(
            b"data",
            &[
                &[0u8; 8][..],
                b" 00000000 00000840 000001C0 0000000000010000 00000000",
            ]
            .concat(),
        );
        let freeform = box_wrap(b"----", &[name, data].concat());
        let ilst = box_wrap(b"ilst", &freeform);
        let meta = box_wrap(b"meta", &[&[0u8; 4][..], &ilst].concat());
        let udta = box_wrap(b"udta", &meta);
        assert_eq!(find_itunsmpb(&udta), Some((0x840, 0x10000)));
    }
}
