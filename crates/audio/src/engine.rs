//! Playback engine.
//!
//! Two layers:
//! - [`play_stream`]: the original Phase 1 slice (decode → ring → output
//!   to completion), used by the `play_file` CLI.
//! - [`Player`]: the transport engine per PLAN.md §2.1 — a controller
//!   thread owning the state machine, a decode thread owning the decoder
//!   and ring producer, and an output thread owning the consumer. Seek /
//!   load / stop use the epoch flush handshake: the controller bumps the
//!   epoch, the output thread drains stale samples and acks, and only
//!   then does the decode thread seek and resume producing. Pause halts
//!   production and consumption without discarding buffered audio.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use muktosur_core::StreamInfo;
use rtrb::{Consumer, Producer, RingBuffer};

use crate::decode::{Result, SymphoniaDecoder};
use crate::output::{Output, OutputFactory};
use muktosur_core::dsp::{
    apply_gain_dither, db_to_gain, quantize_f64, replaygain_linear, Crossfeed, CrossfeedConfig,
    EqBand, ParametricEq, ReplayGainMode,
};

/// Samples of ring capacity (~1.4 s of stereo at 48 kHz).
const RING_CAPACITY: usize = 1 << 17;
/// Frames decoded/written per chunk.
const CHUNK_FRAMES: usize = 8192;

/// One queue entry: a file, optionally bounded to a frame range
/// (CUE sheet tracks seek to `start` on load and end at `end`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItem {
    pub path: PathBuf,
    pub start: Option<u64>,
    pub end: Option<u64>,
}

impl From<PathBuf> for QueueItem {
    fn from(path: PathBuf) -> Self {
        Self {
            path,
            start: None,
            end: None,
        }
    }
}

#[derive(Debug)]
pub struct PlayStats {
    pub info: StreamInfo,
    pub frames_played: u64,
}

/// Play `decoder` to completion through `output` on separate threads.
pub fn play_stream(decoder: SymphoniaDecoder, output: &mut dyn Output) -> Result<PlayStats> {
    let info = decoder.stream_info();
    let channels = info.channels.max(1) as usize;
    let (mut producer, mut consumer) = RingBuffer::new(RING_CAPACITY);
    let decode_done = Arc::new(AtomicBool::new(false));
    let done_flag = Arc::clone(&decode_done);

    let decode_handle = std::thread::spawn(move || -> Result<()> {
        let mut decoder = decoder;
        let mut buf = vec![0i32; CHUNK_FRAMES * channels];
        let result = loop {
            match decoder.next_chunk(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    for &sample in &buf[..n] {
                        while producer.push(sample).is_err() {
                            std::thread::yield_now();
                        }
                    }
                }
                Err(e) => break Err(e),
            }
        };
        done_flag.store(true, Ordering::Release);
        result
    });

    let mut buf = vec![0i32; CHUNK_FRAMES * channels];
    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            match consumer.pop() {
                Ok(sample) => {
                    buf[filled] = sample;
                    filled += 1;
                }
                Err(_) => {
                    if decode_done.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::yield_now();
                }
            }
        }
        if filled > 0 {
            output.write_interleaved_i32(&buf[..filled])?;
        }
        if filled == 0 && decode_done.load(Ordering::Acquire) && consumer.pop().is_err() {
            break;
        }
    }

    match decode_handle.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("decode thread panicked".into()),
    }

    Ok(PlayStats {
        info,
        frames_played: output.frames_written(),
    })
}

// ---------------------------------------------------------------------------
// Player: controller + decode + output threads
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerState {
    Stopped,
    Playing,
    Paused,
    Seeking,
    Ended,
}

impl PlayerState {
    fn to_u8(self) -> u8 {
        match self {
            PlayerState::Stopped => 0,
            PlayerState::Playing => 1,
            PlayerState::Paused => 2,
            PlayerState::Seeking => 3,
            PlayerState::Ended => 4,
        }
    }
    fn from_u8(v: u8) -> Self {
        match v {
            1 => PlayerState::Playing,
            2 => PlayerState::Paused,
            3 => PlayerState::Seeking,
            4 => PlayerState::Ended,
            _ => PlayerState::Stopped,
        }
    }
}

#[derive(Clone, Copy)]
struct OpenedFormat {
    source_rate: u32,
    out_rate: u32,
    channels: u16,
    bits: u16,
}

impl OpenedFormat {
    fn needs_reopen(self, info: StreamInfo) -> bool {
        self.channels != info.channels
            || (info.bits_per_sample != 0 && self.bits != info.bits_per_sample)
            || (self.out_rate != info.sample_rate && self.source_rate != info.sample_rate)
    }
}

#[derive(Clone, Copy)]
struct BoundaryEntry {
    index: usize,
    /// Frame in the current epoch's output-rate timeline.
    frame: u64,
    /// File-relative start frame of the new track (for CUE sheets).
    track_start: Option<u64>,
    info: StreamInfo,
    rg_gain: f64,
}

#[derive(Clone, Copy)]
struct FormatTransition {
    index: usize,
    info: StreamInfo,
    track_start: Option<u64>,
    rg_gain: f64,
}

/// Queue repeat behaviour at end-of-queue / end-of-track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    fn to_u8(self) -> u8 {
        match self {
            RepeatMode::Off => 0,
            RepeatMode::All => 1,
            RepeatMode::One => 2,
        }
    }
    fn from_u8(v: u8) -> Self {
        match v {
            1 => RepeatMode::All,
            2 => RepeatMode::One,
            _ => RepeatMode::Off,
        }
    }
}

struct Shared {
    state: AtomicU8,
    paused: AtomicBool,
    position_frames: AtomicU64,
    seek_target: AtomicU64,
    epoch: AtomicU64,
    acked_epoch: AtomicU64,
    decode_eof: AtomicBool,
    playback_finished: AtomicBool,
    gapless_loading: AtomicBool,
    format_drain: AtomicBool,
    output_ready: AtomicBool,
    /// True while `decode_thread` is inside a guarded `producer.push` call
    /// for the current epoch. `output_thread` waits for this to clear before
    /// draining the ring on an epoch bump so no stale sample can leak past
    /// the drain (eliminating the check-then-push TOCTOU).
    producer_in_push: AtomicBool,
    shutdown: AtomicBool,
    error: Mutex<Option<String>>,
    last_error: Mutex<Option<String>>,
    /// `(epoch, info)`: info is only trustworthy for reopens when the
    /// epoch matches the current one (see `current_info_for_epoch`).
    current_info: Mutex<Option<(u64, StreamInfo)>>,
    pending_info: Mutex<Option<StreamInfo>>,
    pending_transition: Mutex<Option<FormatTransition>>,
    opened_format: Mutex<Option<OpenedFormat>>,
    boundaries: Mutex<VecDeque<BoundaryEntry>>,
    current_index: AtomicU64,
    volume_target_db_bits: AtomicU64,
    rg_target_gain_bits: AtomicU64,
    rg_settings: Mutex<(ReplayGainMode, f64)>,
    output_rate: AtomicU64,
    output_bit_perfect: AtomicBool,
    output_backend: Mutex<Option<&'static str>>,
    play_generation: AtomicU64,
    eq_config: Mutex<(Vec<EqBand>, Option<CrossfeedConfig>)>,
    eq_generation: AtomicU64,
    repeat_mode: AtomicU8,
    shuffle: AtomicBool,
    up_next_count: AtomicU64,
    fades_enabled: bool,
    fade_ms: u32,
}

impl Shared {
    fn new(fades_enabled: bool, fade_ms: u32, rg_mode: ReplayGainMode, rg_preamp_db: f64) -> Self {
        Self {
            state: AtomicU8::new(PlayerState::Stopped.to_u8()),
            paused: AtomicBool::new(false),
            position_frames: AtomicU64::new(0),
            seek_target: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            acked_epoch: AtomicU64::new(0),
            decode_eof: AtomicBool::new(false),
            playback_finished: AtomicBool::new(false),
            gapless_loading: AtomicBool::new(false),
            format_drain: AtomicBool::new(false),
            output_ready: AtomicBool::new(true),
            producer_in_push: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            error: Mutex::new(None),
            last_error: Mutex::new(None),
            current_info: Mutex::new(None),
            pending_info: Mutex::new(None),
            pending_transition: Mutex::new(None),
            opened_format: Mutex::new(None),
            boundaries: Mutex::new(VecDeque::new()),
            current_index: AtomicU64::new(u64::MAX),
            volume_target_db_bits: AtomicU64::new(0.0f64.to_bits()),
            rg_target_gain_bits: AtomicU64::new(1.0f64.to_bits()),
            rg_settings: Mutex::new((rg_mode, rg_preamp_db)),
            output_rate: AtomicU64::new(0),
            output_bit_perfect: AtomicBool::new(false),
            output_backend: Mutex::new(None),
            play_generation: AtomicU64::new(0),
            eq_config: Mutex::new((Vec::new(), None)),
            eq_generation: AtomicU64::new(0),
            repeat_mode: AtomicU8::new(0),
            shuffle: AtomicBool::new(false),
            up_next_count: AtomicU64::new(0),
            fades_enabled,
            fade_ms,
        }
    }
    fn bump_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn set_error(&self, msg: String) {
        if let Ok(mut slot) = self.error.lock() {
            *slot = Some(msg);
        }
    }
    fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut slot| slot.take())
    }
    fn set_last_error(&self, msg: String) {
        if let Ok(mut slot) = self.last_error.lock() {
            *slot = Some(msg);
        }
    }
    fn clear_last_error(&self) {
        if let Ok(mut slot) = self.last_error.lock() {
            *slot = None;
        }
    }
    fn set_pending_info(&self, info: StreamInfo) {
        if let Ok(mut slot) = self.pending_info.lock() {
            *slot = Some(info);
        }
    }
    fn take_pending_info(&self) -> Option<StreamInfo> {
        self.pending_info
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }
    fn clear_pending_info(&self) {
        if let Ok(mut slot) = self.pending_info.lock() {
            *slot = None;
        }
    }
    /// Current-track info only if loaded under `epoch`. Stale info from a
    /// previous track (e.g. after Play started a new track whose load has
    /// not landed yet) must never drive an output reopen.
    fn current_info_for_epoch(&self, epoch: u64) -> Option<StreamInfo> {
        self.current_info
            .lock()
            .ok()
            .and_then(|g| *g)
            .filter(|(e, _)| *e == epoch)
            .map(|(_, info)| info)
    }
    fn set_current_info(&self, epoch: u64, info: StreamInfo) {
        if let Ok(mut slot) = self.current_info.lock() {
            *slot = Some((epoch, info));
        }
    }
    fn set_pending_transition(&self, tr: FormatTransition) {
        if let Ok(mut slot) = self.pending_transition.lock() {
            *slot = Some(tr);
        }
    }
    fn take_pending_transition(&self) -> Option<FormatTransition> {
        self.pending_transition
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }
    fn clear_pending_transition(&self) {
        if let Ok(mut slot) = self.pending_transition.lock() {
            *slot = None;
        }
    }
    fn compute_rg(&self, info: StreamInfo) -> f64 {
        let (mode, preamp) = self
            .rg_settings
            .lock()
            .map(|g| *g)
            .unwrap_or((ReplayGainMode::Off, 0.0));
        replaygain_linear(
            info.replaygain_track_db,
            info.replaygain_album_db,
            info.replaygain_peak,
            preamp,
            mode,
        )
    }
}

enum PlayerCommand {
    Play(PathBuf),
    PlayQueue(Vec<QueueItem>),
    PlayQueueAt(Vec<QueueItem>, usize),
    LoadQueue(Vec<QueueItem>, usize),
    UpdateQueue(Vec<QueueItem>, usize),
    Pause,
    Resume,
    Stop,
    Seek(u64),
    Next,
    Prev,
    Restart,
    SetVolumeDb(f64),
    SetRepeat(RepeatMode),
    SetShuffle(bool),
    /// Append a queue index to the up-next list (played at next advance).
    QueueNext(usize),
    ClearUpNext,
    SetReplayGain(ReplayGainMode, f64),
    SetEq(Vec<EqBand>),
    SetCrossfeed(Option<CrossfeedConfig>),
    Shutdown,
}

enum DecodeCommand {
    Load {
        path: PathBuf,
        epoch: u64,
        start: Option<u64>,
        end: Option<u64>,
    },
    /// Open the next queue track without an epoch bump: production
    /// continues into the same ring (gapless when formats match), or
    /// waits for the ring to drain before reopening when formats differ.
    LoadGapless {
        path: PathBuf,
        index: usize,
        epoch: u64,
        start: Option<u64>,
        end: Option<u64>,
    },
    Seek {
        frames: u64,
        epoch: u64,
    },
    Stop {
        epoch: u64,
    },
    SetPaused(bool),
    Shutdown,
}

enum DecodeEvent {
    Loaded { info: StreamInfo, epoch: u64 },
    SeekDone { epoch: u64 },
    Ended { epoch: u64 },
    Failed { msg: String, epoch: u64 },
}

fn wait_ack(shared: &Shared, epoch: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while shared.acked_epoch.load(Ordering::SeqCst) < epoch
        && Instant::now() < deadline
        && !shared.shutdown.load(Ordering::SeqCst)
    {
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn wait_output_ready(shared: &Shared, epoch: u64) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !shared.output_ready.load(Ordering::SeqCst)
        && shared.epoch.load(Ordering::SeqCst) == epoch
        && !shared.paused.load(Ordering::SeqCst)
        && !shared.shutdown.load(Ordering::SeqCst)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }
}

use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};

/// Streaming sample-rate converter between the decoder and the ring,
/// engaged only when the negotiated output rate differs from the
/// source rate (ALSA nearest-rate fallback). The FFT resampler's
/// startup delay is skipped at stream start and flushed at EOF by
/// feeding silence until the expected output frame count is produced.
struct ResamplerWrapper {
    inner: Box<dyn Resampler<f64>>,
    in_rate: u32,
    out_rate: u32,
    channels: usize,
    in_chunk: usize,
    in_buf: Vec<f64>,
    out_buf: Vec<f64>,
    stage: Vec<i32>,
    delay_skip: usize,
    delay_total: usize,
    real_in_frames: u64,
    total_out_frames: u64,
    emitted_frames: u64,
}

impl ResamplerWrapper {
    fn new(in_rate: u32, out_rate: u32, channels: usize) -> Result<Self> {
        let inner = Fft::<f64>::new(
            in_rate as usize,
            out_rate as usize,
            1024,
            channels,
            FixedSync::Input,
        )
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })?;
        let in_chunk = inner.input_frames_next();
        let out_cap = inner.output_frames_max();
        let delay = inner.output_delay();
        Ok(Self {
            inner: Box::new(inner),
            in_rate,
            out_rate,
            channels,
            in_chunk,
            in_buf: vec![0.0; channels * in_chunk],
            out_buf: vec![0.0; channels * out_cap],
            stage: Vec::new(),
            delay_skip: delay,
            delay_total: delay,
            real_in_frames: 0,
            total_out_frames: 0,
            emitted_frames: 0,
        })
    }

    /// Convert staged i32 samples, appending converted i32 to `out`.
    /// With `eof`, also flushes the resampler tail with silence.
    fn process_stage(&mut self, eof: bool, out: &mut Vec<i32>) -> Result<()> {
        let mut iterations = 0u32;
        loop {
            let stage_frames = self.stage.len() / self.channels;
            if stage_frames < self.in_chunk && !eof {
                break;
            }
            iterations += 1;
            if iterations > 10_000 {
                return Err("resampler flush did not converge".into());
            }
            let feed_frames = stage_frames.min(self.in_chunk);
            for i in 0..self.in_chunk * self.channels {
                self.in_buf[i] = if i < feed_frames * self.channels {
                    self.stage[i] as f64 / 2147483648.0
                } else {
                    0.0
                };
            }
            self.real_in_frames += feed_frames as u64;
            let indexing = if feed_frames > 0 && feed_frames < self.in_chunk {
                Indexing::new().partial_len(feed_frames)
            } else {
                Indexing::new()
            };
            let (consumed, produced) = {
                let input_adapter =
                    InterleavedSlice::new(&self.in_buf, self.channels, self.in_chunk).map_err(
                        |e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() },
                    )?;
                let out_capacity = self.out_buf.len() / self.channels;
                let mut output_adapter =
                    InterleavedSlice::new_mut(&mut self.out_buf, self.channels, out_capacity)
                        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                            e.to_string().into()
                        })?;
                self.inner
                    .process_into_buffer(&input_adapter, &mut output_adapter, Some(&indexing))
                    .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                        e.to_string().into()
                    })?
            };
            let drain_samples = (consumed * self.channels).min(self.stage.len());
            self.stage.drain(..drain_samples);
            self.total_out_frames += produced as u64;
            // During EOF flush, cap emitted frames at the expected total
            // (the final zero-fed chunk otherwise overshoots by up to a
            // whole chunk of trailing frames).
            let cap: Option<u64> = if eof {
                Some(
                    (self.real_in_frames as f64 * self.out_rate as f64 / self.in_rate as f64).ceil()
                        as u64,
                )
            } else {
                None
            };
            for f in 0..produced {
                if self.delay_skip > 0 {
                    self.delay_skip -= 1;
                    continue;
                }
                if let Some(cap) = cap {
                    if self.emitted_frames >= cap {
                        break;
                    }
                }
                for c in 0..self.channels {
                    let v = self.out_buf[f * self.channels + c];
                    out.push((v.clamp(-1.0, 1.0) * 2147483648.0) as i32);
                }
                self.emitted_frames += 1;
            }
            if !eof {
                continue;
            }
            let expected = self.delay_total as u64
                + (self.real_in_frames as f64 * self.out_rate as f64 / self.in_rate as f64).ceil()
                    as u64;
            if self.total_out_frames >= expected {
                break;
            }
            // else loop: feed another silence chunk to flush the tail.
        }
        Ok(())
    }
}

/// Push samples into the ring, aborting the moment the epoch moves
/// or shutdown is requested. Returns false if aborted.
///
/// Uses `shared.producer_in_push` (Dekker-style `SeqCst` handshake with
/// `output_thread`'s epoch drain) so a preemption between the epoch check
/// and `producer.push` can never leak a stale sample into the next epoch.
fn push_to_ring(
    producer: &mut Producer<i32>,
    samples: &[i32],
    shared: &Shared,
    seen_epoch: u64,
) -> bool {
    struct PushGuard<'a>(&'a AtomicBool);
    impl Drop for PushGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    for &sample in samples {
        loop {
            shared.producer_in_push.store(true, Ordering::SeqCst);
            let guard = PushGuard(&shared.producer_in_push);
            if shared.epoch.load(Ordering::SeqCst) != seen_epoch
                || shared.shutdown.load(Ordering::SeqCst)
            {
                return false;
            }
            if producer.push(sample).is_ok() {
                break;
            }
                // Ring is full: release the guard while yielding (or sleeping
                // briefly when paused to avoid a 100% CPU spin).
                drop(guard);
                while producer.is_full() {
                    if shared.epoch.load(Ordering::SeqCst) != seen_epoch
                        || shared.shutdown.load(Ordering::SeqCst)
                    {
                        return false;
                    }
                    if shared.paused.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(1));
                    } else {
                        std::thread::yield_now();
                    }
                }
        }
    }
    true
}

fn decode_thread(
    mut producer: Producer<i32>,
    cmd_rx: crossbeam_channel::Receiver<DecodeCommand>,
    evt_tx: crossbeam_channel::Sender<DecodeEvent>,
    shared: Arc<Shared>,
) {
    use crossbeam_channel::TryRecvError;
    let mut decoder: Option<SymphoniaDecoder> = None;
    let mut production_paused = false;
    let mut production_finished = false;
    // Epoch of the load/seek/stop most recently handled. Production is
    // aborted the moment the shared epoch moves past this, so no stale
    // samples can land in the ring after the output thread's flush+ack.
    let mut seen_epoch: u64 = 0;
    // Output-rate frames produced in the current epoch timeline (0 at
    // Load/Seek/format-reopen); gapless boundary markers are taken from
    // this counter so they align with output_thread even when resampling.
    let mut frames_timeline: u64 = 0;
    // Source-file position of the current decoder (seek-aware). Unlike
    // frames_timeline (epoch-relative, for boundary markers), this is
    // what CUE end boundaries compare against.
    let mut source_timeline: u64 = 0;
    let mut production_channels: usize = 2;
    let mut resampler: Option<ResamplerWrapper> = None;
    let mut resampled_out: Vec<i32> = Vec::new();
    let mut current_end: Option<u64> = None;
    let mut buf = vec![0i32; CHUNK_FRAMES * 2];

    loop {
        match cmd_rx.try_recv() {
            Ok(DecodeCommand::Shutdown) => break,
            Ok(DecodeCommand::SetPaused(p)) => production_paused = p,
            Ok(DecodeCommand::Load {
                path,
                epoch,
                start,
                end,
            }) => {
                seen_epoch = epoch;
                resampler = None;
                shared.gapless_loading.store(false, Ordering::SeqCst);
                wait_ack(&shared, epoch);
                shared.decode_eof.store(false, Ordering::SeqCst);
                production_finished = false;
                current_end = end;
                match SymphoniaDecoder::open(&path) {
                    Ok(mut d) => {
                        let info = d.stream_info();
                        let ch = info.channels.max(1) as usize;
                        production_channels = ch;
                        frames_timeline = 0;
                        source_timeline = start.unwrap_or(0);
                        let decode_frames = CHUNK_FRAMES.min((RING_CAPACITY / ch).max(1));
                        buf.resize(decode_frames * ch, 0);
                        match start {
                            Some(s) => match d.seek(s) {
                                Ok(()) => {
                                    decoder = Some(d);
                                    let paused_now = shared.paused.load(Ordering::SeqCst);
                                    production_paused = paused_now;
                                    if !paused_now {
                                        shared.output_ready.store(false, Ordering::SeqCst);
                                    }
                                    let _ = evt_tx.send(DecodeEvent::Loaded {
                                        info,
                                        epoch: seen_epoch,
                                    });
                                    if !paused_now {
                                        wait_output_ready(&shared, seen_epoch);
                                        production_paused = shared.paused.load(Ordering::SeqCst);
                                    }
                                }
                                Err(e) => {
                                    decoder = None;
                                    let _ = evt_tx.send(DecodeEvent::Failed {
                                        msg: e.to_string(),
                                        epoch: seen_epoch,
                                    });
                                }
                            },
                            None => {
                                decoder = Some(d);
                                let paused_now = shared.paused.load(Ordering::SeqCst);
                                production_paused = paused_now;
                                if !paused_now {
                                    shared.output_ready.store(false, Ordering::SeqCst);
                                }
                                let _ = evt_tx.send(DecodeEvent::Loaded {
                                    info,
                                    epoch: seen_epoch,
                                });
                                if !paused_now {
                                    wait_output_ready(&shared, seen_epoch);
                                    production_paused = shared.paused.load(Ordering::SeqCst);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        decoder = None;
                        let _ = evt_tx.send(DecodeEvent::Failed {
                            msg: e.to_string(),
                            epoch: seen_epoch,
                        });
                    }
                }
            }
            Ok(DecodeCommand::Seek { frames, epoch }) => {
                seen_epoch = epoch;
                resampler = None;
                shared.gapless_loading.store(false, Ordering::SeqCst);
                wait_ack(&shared, epoch);
                shared.decode_eof.store(false, Ordering::SeqCst);
                production_finished = false;
                match decoder.as_mut() {
                    Some(d) => match d.seek(frames) {
                        Ok(()) => {
                            frames_timeline = 0;
                            source_timeline = frames;
                            let _ = evt_tx.send(DecodeEvent::SeekDone { epoch: seen_epoch });
                        }
                        Err(e) => {
                            production_finished = true;
                            if shared.epoch.load(Ordering::SeqCst) == seen_epoch {
                                shared.decode_eof.store(true, Ordering::SeqCst);
                            }
                            let _ = evt_tx.send(DecodeEvent::Failed {
                                msg: e.to_string(),
                                epoch: seen_epoch,
                            });
                        }
                    },
                    None => {
                        let _ = evt_tx.send(DecodeEvent::Failed {
                            msg: "seek with no track loaded".to_string(),
                            epoch: seen_epoch,
                        });
                    }
                }
            }
            Ok(DecodeCommand::LoadGapless {
                path,
                index,
                epoch,
                start,
                end,
            }) => {
                if epoch != seen_epoch || shared.epoch.load(Ordering::SeqCst) != epoch {
                    shared.gapless_loading.store(false, Ordering::SeqCst);
                    continue;
                }
                match SymphoniaDecoder::open(&path) {
                    Ok(mut d) => {
                        let info = d.stream_info();
                        let seek_result = match start {
                            Some(s) => d.seek(s),
                            None => Ok(()),
                        };
                        if epoch != seen_epoch
                            || shared.epoch.load(Ordering::SeqCst) != epoch
                            || shared.shutdown.load(Ordering::SeqCst)
                        {
                            shared.gapless_loading.store(false, Ordering::SeqCst);
                            continue;
                        }
                        match seek_result {
                            Ok(()) => {
                                let need_reopen = shared
                                    .opened_format
                                    .lock()
                                    .ok()
                                    .and_then(|g| *g)
                                    .map(|f| f.needs_reopen(info))
                                    .unwrap_or(true);
                                let rg_gain = shared.compute_rg(info);
                                if !need_reopen {
                                    // Same output format: enqueue boundary directly
                                    // before pushing any Track 2 samples into the ring.
                                    if let Ok(mut q) = shared.boundaries.lock() {
                                        q.push_back(BoundaryEntry {
                                            index,
                                            frame: frames_timeline,
                                            track_start: start,
                                            info,
                                            rg_gain,
                                        });
                                    }
                                    let ch = info.channels.max(1) as usize;
                                    production_channels = ch;
                                    buf.resize(CHUNK_FRAMES * ch, 0);
                                    current_end = end;
                                    source_timeline = start.unwrap_or(0);
                                    // Drop any EOF-flushed resampler so the next track
                                    // initializes fresh delay/flush counters if needed.
                                    resampler = None;
                                    decoder = Some(d);
                                    production_finished = false;
                                    shared.decode_eof.store(false, Ordering::SeqCst);
                                    shared.gapless_loading.store(false, Ordering::SeqCst);
                                } else {
                                    // Different format: drain Track 1 from the ring and
                                    // reopen output before producing Track 2 samples.
                                    shared.set_pending_transition(FormatTransition {
                                        index,
                                        info,
                                        track_start: start,
                                        rg_gain,
                                    });
                                    shared.format_drain.store(true, Ordering::SeqCst);
                                    shared.gapless_loading.store(false, Ordering::SeqCst);
                                    while shared.format_drain.load(Ordering::SeqCst)
                                        && shared.epoch.load(Ordering::SeqCst) == seen_epoch
                                        && !shared.shutdown.load(Ordering::SeqCst)
                                    {
                                        std::thread::sleep(Duration::from_millis(1));
                                    }
                                    if shared.epoch.load(Ordering::SeqCst) != seen_epoch
                                        || shared.shutdown.load(Ordering::SeqCst)
                                    {
                                        shared.format_drain.store(false, Ordering::SeqCst);
                                        shared.clear_pending_transition();
                                        continue;
                                    }
                                    let opened_ok =
                                        shared.opened_format.lock().ok().and_then(|g| *g).is_some();
                                    if !opened_ok {
                                        decoder = None;
                                        production_finished = true;
                                        continue;
                                    }
                                    let ch = info.channels.max(1) as usize;
                                    production_channels = ch;
                                    buf.resize(CHUNK_FRAMES * ch, 0);
                                    current_end = end;
                                    frames_timeline = 0;
                                    source_timeline = start.unwrap_or(0);
                                    resampler = None;
                                    decoder = Some(d);
                                    production_finished = false;
                                    production_paused = shared.paused.load(Ordering::SeqCst);
                                    shared.decode_eof.store(false, Ordering::SeqCst);
                                }
                            }
                            Err(e) => {
                                production_finished = true;
                                if shared.epoch.load(Ordering::SeqCst) == seen_epoch {
                                    shared.decode_eof.store(true, Ordering::SeqCst);
                                }
                                let _ = evt_tx.send(DecodeEvent::Failed {
                                    msg: e.to_string(),
                                    epoch: seen_epoch,
                                });
                                // Clear after queuing Failed so controller_thread
                                // drains the error before checking playback_finished.
                                shared.gapless_loading.store(false, Ordering::SeqCst);
                            }
                        }
                    }
                    Err(e) => {
                        if epoch != seen_epoch || shared.epoch.load(Ordering::SeqCst) != epoch {
                            shared.gapless_loading.store(false, Ordering::SeqCst);
                            continue;
                        }
                        production_finished = true;
                        shared.decode_eof.store(true, Ordering::SeqCst);
                        let _ = evt_tx.send(DecodeEvent::Failed {
                            msg: e.to_string(),
                            epoch: seen_epoch,
                        });
                        shared.gapless_loading.store(false, Ordering::SeqCst);
                    }
                }
            }
            Ok(DecodeCommand::Stop { epoch }) => {
                seen_epoch = epoch;
                resampler = None;
                shared.gapless_loading.store(false, Ordering::SeqCst);
                wait_ack(&shared, epoch);
                decoder = None;
                current_end = None;
                production_finished = false;
                shared.decode_eof.store(false, Ordering::SeqCst);
            }
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {
                if production_paused || production_finished {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                if shared.epoch.load(Ordering::SeqCst) != seen_epoch {
                    // A load/seek/stop is in flight; its command is queued
                    // and will be handled at the top of the loop. Produce
                    // nothing until then.
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                if !shared.output_ready.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                if let Some(end) = current_end {
                    if source_timeline >= end && !production_finished {
                        // CUE-track end reached: flush and signal EOF
                        // exactly like a natural track end.
                        let mut flush_failed = false;
                        if let Some(mut w) = resampler.take() {
                            resampled_out.clear();
                            match w.process_stage(true, &mut resampled_out) {
                                Ok(()) => {
                                    let ch = production_channels.max(1);
                                    frames_timeline += (resampled_out.len() / ch) as u64;
                                    push_to_ring(
                                        &mut producer,
                                        &resampled_out,
                                        &shared,
                                        seen_epoch,
                                    );
                                }
                                Err(e) => {
                                    flush_failed = true;
                                    let _ = evt_tx.send(DecodeEvent::Failed {
                                        msg: format!("resampler flush: {e}"),
                                        epoch: seen_epoch,
                                    });
                                }
                            }
                        }
                        production_finished = true;
                        if shared.epoch.load(Ordering::SeqCst) == seen_epoch {
                            shared.decode_eof.store(true, Ordering::SeqCst);
                        }
                        // A flush failure already skipped this track via the
                        // Failed handler; Ended would skip a second track.
                        if !flush_failed {
                            let _ = evt_tx.send(DecodeEvent::Ended { epoch: seen_epoch });
                        }
                        continue;
                    }
                }
                let Some(d) = decoder.as_mut() else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                if producer.slots() < buf.len() {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                // Engage the resampler when the negotiated output rate
                // differs from the source rate (ALSA nearest-rate fallback).
                let target_rate = shared.output_rate.load(Ordering::SeqCst) as u32;
                if target_rate == 0 {
                    // Rate is zeroed while the output reopens. Wait instead
                    // of dropping the resampler (and its staged samples);
                    // the reopen restores a rate and production resumes.
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                let source_rate = d.stream_info().sample_rate;
                if target_rate > 0 && target_rate != source_rate {
                    let needs_new = match &resampler {
                        None => true,
                        Some(w) => {
                            w.in_rate != source_rate
                                || w.out_rate != target_rate
                                || w.channels != production_channels
                        }
                    };
                    if needs_new {
                        match ResamplerWrapper::new(source_rate, target_rate, production_channels) {
                            Ok(w) => resampler = Some(w),
                            Err(e) => {
                                production_finished = true;
                                shared.decode_eof.store(true, Ordering::SeqCst);
                                let _ = evt_tx.send(DecodeEvent::Failed {
                                    msg: format!("resampler: {e}"),
                                    epoch: seen_epoch,
                                });
                                continue;
                            }
                        }
                    }
                } else {
                    resampler = None;
                }
                match d.next_chunk(&mut buf) {
                    Ok(0) => {
                        let mut flush_failed = false;
                        if let Some(mut w) = resampler.take() {
                            resampled_out.clear();
                            match w.process_stage(true, &mut resampled_out) {
                                Ok(()) => {
                                    let ch = production_channels.max(1);
                                    frames_timeline += (resampled_out.len() / ch) as u64;
                                    push_to_ring(
                                        &mut producer,
                                        &resampled_out,
                                        &shared,
                                        seen_epoch,
                                    );
                                }
                                Err(e) => {
                                    flush_failed = true;
                                    let _ = evt_tx.send(DecodeEvent::Failed {
                                        msg: format!("resampler flush: {e}"),
                                        epoch: seen_epoch,
                                    });
                                }
                            }
                        }
                        production_finished = true;
                        if shared.epoch.load(Ordering::SeqCst) == seen_epoch {
                            shared.decode_eof.store(true, Ordering::SeqCst);
                        }
                        // A flush failure already skipped this track via the
                        // Failed handler; Ended would skip a second track.
                        if !flush_failed {
                            let _ = evt_tx.send(DecodeEvent::Ended { epoch: seen_epoch });
                        }
                    }
                    Ok(n) => {
                        let ch = production_channels.max(1);
                        let n = if let Some(end) = current_end {
                            let budget =
                                (end.saturating_sub(source_timeline) as usize).saturating_mul(ch);
                            n.min(budget)
                        } else {
                            n
                        };
                        source_timeline += (n / ch) as u64;
                        if let Some(w) = resampler.as_mut() {
                            w.stage.extend_from_slice(&buf[..n]);
                            resampled_out.clear();
                            match w.process_stage(false, &mut resampled_out) {
                                Ok(()) => {
                                    frames_timeline += (resampled_out.len() / ch) as u64;
                                    push_to_ring(
                                        &mut producer,
                                        &resampled_out,
                                        &shared,
                                        seen_epoch,
                                    );
                                }
                                Err(e) => {
                                    production_finished = true;
                                    shared.decode_eof.store(true, Ordering::SeqCst);
                                    let _ = evt_tx.send(DecodeEvent::Failed {
                                        msg: format!("resampler: {e}"),
                                        epoch: seen_epoch,
                                    });
                                }
                            }
                        } else {
                            frames_timeline += (n / ch) as u64;
                            push_to_ring(&mut producer, &buf[..n], &shared, seen_epoch);
                        }
                    }
                    Err(e) => {
                        production_finished = true;
                        shared.decode_eof.store(true, Ordering::SeqCst);
                        let _ = evt_tx.send(DecodeEvent::Failed {
                            msg: e.to_string(),
                            epoch: seen_epoch,
                        });
                    }
                }
            }
        }
    }
}

/// Linear fade-in ramp state: gain rises 0 → 1 over `total` frames.
struct FadeIn {
    remaining: u64,
    total: u64,
}

impl FadeIn {
    fn apply(&mut self, samples: &mut [i32], channels: usize) {
        if self.remaining == 0 || self.total == 0 {
            return;
        }
        let frames = samples.len() / channels;
        for f in 0..frames {
            if self.remaining == 0 {
                break;
            }
            let done = self.total - self.remaining;
            let gain = done as f64 / self.total as f64;
            if gain < 1.0 {
                for s in &mut samples[f * channels..(f + 1) * channels] {
                    *s = (*s as f64 * gain) as i32;
                }
            }
            self.remaining -= 1;
        }
    }
}

/// Linear fade-out over exactly the frames present in `samples`.
fn apply_fade_out(samples: &mut [i32], channels: usize) {
    let frames = samples.len() / channels;
    if frames == 0 {
        return;
    }
    for f in 0..frames {
        let gain = 1.0 - (f as f64 / frames as f64);
        if gain < 1.0 {
            for s in &mut samples[f * channels..(f + 1) * channels] {
                *s = (*s as f64 * gain) as i32;
            }
        }
    }
}

/// Collect up to `max_samples` whole-frame samples for a fade-out tail:
/// front of `buffer` first, then the ring. Returns the tail and how many
/// of its samples came from `buffer` (so a pause can drain just those).
fn collect_tail(
    buffer: &[i32],
    consumer: &mut Consumer<i32>,
    max_samples: usize,
    channels: usize,
) -> (Vec<i32>, usize) {
    let from_buf = (buffer.len() / channels * channels).min(max_samples);
    let mut tail: Vec<i32> = buffer[..from_buf].to_vec();
    while tail.len() < max_samples {
        match consumer.pop() {
            Ok(s) => tail.push(s),
            Err(_) => break,
        }
    }
    let whole = tail.len() / channels * channels;
    tail.truncate(whole);
    (tail, from_buf)
}

enum OutputSource {
    Fixed(Box<dyn Output>),
    Factory(Box<dyn OutputFactory>),
}

struct DspState {
    vol_db_current: f64,
    rg_current: f64,
    rng_state: u64,
    scratch_f64: Vec<f64>,
    scratch_dsp: Vec<i32>,
    eq_state: Option<ParametricEq>,
    cf_state: Option<Crossfeed>,
    eq_seen_gen: u64,
    eq_seen_rate: u32,
    eq_seen_channels: usize,
}

/// Apply the current DSP chain (EQ, crossfeed, volume, ReplayGain, limiter,
/// dither) to a short fade-out tail so pausing or seeking at attenuated
/// volume / ReplayGain never bursts raw 0 dB audio.
fn apply_dsp_to_tail(tail: &mut [i32], channels: usize, target_bits: u16, dsp: &mut DspState) {
    let filters_active = dsp.eq_state.is_some() || dsp.cf_state.is_some();
    let bypass = dsp.vol_db_current == 0.0 && dsp.rg_current == 1.0 && !filters_active;
    if bypass || tail.is_empty() {
        return;
    }
    let gain = db_to_gain(dsp.vol_db_current) * dsp.rg_current;
    if filters_active {
        dsp.scratch_f64.clear();
        dsp.scratch_f64.reserve(tail.len());
        for &s in tail.iter() {
            dsp.scratch_f64.push(s as f64 / 2147483648.0);
        }
        if let Some(eq) = dsp.eq_state.as_mut() {
            eq.process(&mut dsp.scratch_f64, channels);
        }
        if let Some(cf) = dsp.cf_state.as_mut() {
            cf.process_stereo(&mut dsp.scratch_f64);
        }
        quantize_f64(
            &dsp.scratch_f64,
            channels,
            gain,
            gain,
            target_bits,
            &mut dsp.rng_state,
            &mut dsp.scratch_dsp,
        );
    } else {
        apply_gain_dither(
            tail,
            channels,
            gain,
            gain,
            target_bits,
            &mut dsp.rng_state,
            &mut dsp.scratch_f64,
            &mut dsp.scratch_dsp,
        );
    }
    if dsp.scratch_dsp.len() == tail.len() {
        tail.copy_from_slice(&dsp.scratch_dsp);
    }
}

struct TimelineState {
    epoch_out_frames: u64,
    track_boundary_out_frame: u64,
    track_seek_base: u64,
    track_source_rate: u32,
}

impl TimelineState {
    fn update_position(&self, out_rate: u32, shared: &Shared) {
        let track_out_frames = self
            .epoch_out_frames
            .saturating_sub(self.track_boundary_out_frame);
        let source_played =
            if out_rate == 0 || self.track_source_rate == 0 || out_rate == self.track_source_rate {
                track_out_frames
            } else {
                (track_out_frames as u128 * self.track_source_rate as u128 / out_rate as u128)
                    as u64
            };
        shared
            .position_frames
            .store(self.track_seek_base + source_played, Ordering::SeqCst);
    }
}

/// Cross gapless boundaries whose epoch-timeline frame has been
/// reached, updating track metadata/ReplayGain/index and rebasing the
/// reported position onto the new track's file timeline.
fn process_boundaries(shared: &Shared, tl: &mut TimelineState, out_rate: u32) {
    if let Ok(mut q) = shared.boundaries.lock() {
        while let Some(front) = q.front() {
            if front.frame > tl.epoch_out_frames {
                break;
            }
            if let Some(b) = q.pop_front() {
                tl.track_boundary_out_frame = b.frame;
                tl.track_seek_base = b.track_start.unwrap_or(0);
                tl.track_source_rate = b.info.sample_rate;
                shared.current_index.store(b.index as u64, Ordering::SeqCst);
                shared.set_current_info(shared.epoch.load(Ordering::SeqCst), b.info);
                shared
                    .rg_target_gain_bits
                    .store(b.rg_gain.to_bits(), Ordering::SeqCst);
            }
        }
    }
    tl.update_position(out_rate, shared);
}

struct OutputSink {
    current: Option<Box<dyn Output>>,
    factory: Option<Box<dyn OutputFactory>>,
    channels: usize,
    chunk_samples: usize,
    buffer: Vec<i32>,
    fade_frames: u64,
    fade_in: FadeIn,
    /// Latched when `open_fresh` (or a just-reopened write or format-mismatch
    /// check) fails, preventing `output_thread` from spin-reopening until the
    /// next epoch/play/pending transition.
    reopen_failed: bool,
}

impl OutputSink {
    fn release_current(&mut self, shared: &Shared) {
        drop(self.current.take());
        // Pause decode production until a fresh output is opened, so the
        // resampler is not dropped (and staged samples lost) while the
        // negotiated rate is zeroed below.
        shared.output_ready.store(false, Ordering::SeqCst);
        if let Some(f) = self.factory.as_mut() {
            f.release_reservation();
        }
        if let Ok(mut slot) = shared.opened_format.lock() {
            *slot = None;
        }
        shared.output_rate.store(0, Ordering::SeqCst);
        shared.output_bit_perfect.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = shared.output_backend.lock() {
            *slot = None;
        }
    }

    fn handle_write_error(
        &mut self,
        err: Box<dyn std::error::Error + Send + Sync>,
        shared: &Shared,
    ) {
        self.buffer.clear();
        let released = self.current.as_ref().is_some_and(|o| o.is_released());
        if self.factory.is_some() {
            // Recoverable: a factory can reopen. Do NOT record a terminal
            // error — fade-tail writes on epoch flush/pause also land here,
            // and poisoning `shared.error` would kill the next track even
            // when its reopen succeeds. `open_fresh` records the error if
            // the reopen itself fails.
            self.release_current(shared);
        } else {
            shared.set_error(err.to_string());
            if released {
                // Externally released device is freed immediately even
                // without a factory.
                self.release_current(shared);
            }
        }
    }

    fn reopen(&mut self, info: StreamInfo, shared: &Shared) -> bool {
        // Flush held whole frames with the old output first (unless already
        // released by ReserveDevice1, in which case close it immediately).
        if self.current.as_ref().is_some_and(|o| o.is_released()) {
            self.release_current(shared);
        } else if let Some(old) = self.current.as_mut() {
            let whole = self.buffer.len() / self.channels * self.channels;
            if whole > 0 {
                if let Err(e) = old.write_interleaved_i32(&self.buffer[..whole]) {
                    if self.factory.is_some() {
                        // Drop the failing old output and proceed to open the
                        // new track's output instead of stalling silently.
                        self.release_current(shared);
                    } else {
                        self.handle_write_error(e, shared);
                        return false;
                    }
                }
            }
        }
        self.buffer.clear();
        self.open_fresh(info, shared)
    }

    fn open_fresh(&mut self, info: StreamInfo, shared: &Shared) -> bool {
        if self.factory.is_none() {
            // Fixed output: keep it (decode resamples to its rate) instead
            // of dropping it permanently for the session. The error is
            // recorded for visibility but playback continues.
            shared.set_error(format!(
                "track format ({} Hz/{} ch/{}-bit) differs from the fixed \
                 output; reopening requires Player::with_factory",
                info.sample_rate, info.channels, info.bits_per_sample
            ));
            return false;
        }
        if let Some(old) = self.current.take() {
            match &mut self.factory {
                Some(f) => f.recycle(old),
                None => drop(old),
            }
        }
        if let Ok(mut slot) = shared.opened_format.lock() {
            *slot = None;
        }
        match &mut self.factory {
            Some(f) => match f.open(info) {
                Ok(new_out) => {
                    self.channels = new_out.channels().max(1) as usize;
                    self.chunk_samples = CHUNK_FRAMES * self.channels;
                    if shared.fades_enabled {
                        self.fade_frames =
                            ((new_out.sample_rate() / 1000) * shared.fade_ms.max(1)) as u64;
                        self.fade_in.total = self.fade_frames;
                        // Reopens are transparent (write-error recovery,
                        // release/resume, gapless format change): never
                        // re-arm the fade-in here. Discontinuities arm it
                        // in the epoch branch / pause-resume instead.
                        self.fade_in.remaining = 0;
                    }
                    shared.output_ready.store(true, Ordering::SeqCst);
                    let out_rate = new_out.sample_rate();
                    let out_ch = new_out.channels();
                    let out_bits = new_out.bits_per_sample();
                    let bp = new_out.is_bit_perfect();
                    let backend = new_out.backend_name();
                    if let Ok(mut slot) = shared.opened_format.lock() {
                        *slot = Some(OpenedFormat {
                            source_rate: info.sample_rate,
                            out_rate,
                            channels: out_ch,
                            bits: out_bits,
                        });
                    }
                    shared.output_rate.store(out_rate as u64, Ordering::SeqCst);
                    shared.output_bit_perfect.store(bp, Ordering::SeqCst);
                    if let Ok(mut slot) = shared.output_backend.lock() {
                        *slot = Some(backend);
                    }
                    self.current = Some(new_out);
                    self.reopen_failed = false;
                    true
                }
                Err(e) => {
                    shared.output_ready.store(false, Ordering::SeqCst);
                    shared.output_rate.store(0, Ordering::SeqCst);
                    shared.output_bit_perfect.store(false, Ordering::SeqCst);
                    if let Ok(mut slot) = shared.output_backend.lock() {
                        *slot = None;
                    }
                    shared.set_error(e.to_string());
                    self.reopen_failed = true;
                    false
                }
            },
            None => {
                shared.output_ready.store(false, Ordering::SeqCst);
                shared.output_rate.store(0, Ordering::SeqCst);
                shared.output_bit_perfect.store(false, Ordering::SeqCst);
                if let Ok(mut slot) = shared.output_backend.lock() {
                    *slot = None;
                }
                shared.set_error(format!(
                    "track format ({} Hz/{} ch/{}-bit) differs from the fixed \
                     output; reopening requires Player::with_factory",
                    info.sample_rate, info.channels, info.bits_per_sample
                ));
                false
            }
        }
    }

    fn flush_chunk(
        &mut self,
        whole: usize,
        dsp: &mut DspState,
        tl: &mut TimelineState,
        shared: &Shared,
    ) {
        let frames = (whole / self.channels) as u64;
        self.fade_in.apply(&mut self.buffer[..whole], self.channels);
        let out_rate_u32 = self.current.as_ref().map(|o| o.sample_rate()).unwrap_or(0);
        let old_channels = self.channels;
        let out_rate = out_rate_u32.max(1) as f64;
        let chunk_secs = frames as f64 / out_rate;
        let vol_target = f64::from_bits(shared.volume_target_db_bits.load(Ordering::SeqCst));
        let max_delta = 60.0 * chunk_secs / 0.05;
        let vol_end =
            dsp.vol_db_current + (vol_target - dsp.vol_db_current).clamp(-max_delta, max_delta);
        let rg_target = f64::from_bits(shared.rg_target_gain_bits.load(Ordering::SeqCst));
        let rg_end = rg_target + (dsp.rg_current - rg_target) * (-chunk_secs / 0.005).exp();
        let filters_active = dsp.eq_state.is_some() || dsp.cf_state.is_some();
        let bypass = dsp.vol_db_current == 0.0
            && vol_end == 0.0
            && dsp.rg_current == 1.0
            && rg_end == 1.0
            && !filters_active;
        if !bypass {
            let target_bits = self
                .current
                .as_ref()
                .map(|o| o.bits_per_sample())
                .unwrap_or(16);
            if filters_active {
                dsp.scratch_f64.clear();
                dsp.scratch_f64.reserve(whole);
                for &s in &self.buffer[..whole] {
                    dsp.scratch_f64.push(s as f64 / 2147483648.0);
                }
                if let Some(eq) = dsp.eq_state.as_mut() {
                    eq.process(&mut dsp.scratch_f64, self.channels);
                }
                if let Some(cf) = dsp.cf_state.as_mut() {
                    cf.process_stereo(&mut dsp.scratch_f64);
                }
                quantize_f64(
                    &dsp.scratch_f64,
                    self.channels,
                    db_to_gain(dsp.vol_db_current) * dsp.rg_current,
                    db_to_gain(vol_end) * rg_end,
                    target_bits,
                    &mut dsp.rng_state,
                    &mut dsp.scratch_dsp,
                );
            } else {
                apply_gain_dither(
                    &self.buffer[..whole],
                    self.channels,
                    db_to_gain(dsp.vol_db_current) * dsp.rg_current,
                    db_to_gain(vol_end) * rg_end,
                    target_bits,
                    &mut dsp.rng_state,
                    &mut dsp.scratch_f64,
                    &mut dsp.scratch_dsp,
                );
            }
            dsp.vol_db_current = vol_end;
            dsp.rg_current = rg_end;
        }
        let samples = if bypass {
            &self.buffer[..whole]
        } else {
            &dsp.scratch_dsp[..]
        };
        let was_released = self.current.as_ref().is_some_and(|o| o.is_released());
        let frames_before = self
            .current
            .as_ref()
            .map(|o| o.frames_written())
            .unwrap_or(0);
        let first_err = if was_released {
            Some(Box::<dyn std::error::Error + Send + Sync>::from(
                "output device released to higher-priority requester",
            ))
        } else {
            self.current
                .as_mut()
                .expect("output opened")
                .write_interleaved_i32(samples)
                .err()
        };
        let write_result = match first_err {
            None => Ok(()),
            Some(err) => {
                // Frames the old output accepted before failing: only the
                // unwritten tail is retried on the reopened output, never
                // the whole chunk (which would replay the accepted prefix).
                let accepted_samples = if was_released {
                    0
                } else {
                    let delta = self
                        .current
                        .as_ref()
                        .map(|o| o.frames_written().saturating_sub(frames_before))
                        .unwrap_or(0) as usize;
                    (delta * old_channels).min(samples.len())
                };
                // Attempt one transparent reopen on device loss, PipeWire node
                // replacement, or ReserveDevice1 release when factory-backed.
                let released_now =
                    was_released || self.current.as_ref().is_some_and(|o| o.is_released());
                let info = shared.current_info_for_epoch(shared.epoch.load(Ordering::SeqCst));
                if self.factory.is_some() {
                    if let Some(info) = info {
                        if released_now {
                            self.release_current(shared);
                        } else {
                            drop(self.current.take());
                        }
                        if self.open_fresh(info, shared) {
                            let new_rate =
                                self.current.as_ref().map(|o| o.sample_rate()).unwrap_or(0);
                            if new_rate == out_rate_u32 && self.channels == old_channels {
                                let samples = if bypass {
                                    &self.buffer[..whole]
                                } else {
                                    &dsp.scratch_dsp[..]
                                };
                                match self
                                    .current
                                    .as_mut()
                                    .expect("reopened output")
                                    .write_interleaved_i32(&samples[accepted_samples..])
                                {
                                    Ok(()) => Ok(()),
                                    Err(e2) => {
                                        // A just-opened output that cannot
                                        // write is unrecoverable this chunk.
                                        shared.set_error(e2.to_string());
                                        self.reopen_failed = true;
                                        Err(e2)
                                    }
                                }
                            } else {
                                // Format changed mid-chunk: the tail is staged
                                // for the old rate. Drop it (<=1 chunk gap) and
                                // count the chunk as consumed so timelines stay
                                // aligned; decode resyncs at the new rate.
                                eprintln!(
                                    "player: reopened output format changed mid-chunk \
                                     ({}->{} Hz); dropping {} tail frames",
                                    out_rate_u32,
                                    new_rate,
                                    frames - (accepted_samples / old_channels.max(1)) as u64,
                                );
                                Ok(())
                            }
                        } else {
                            // `open_fresh` already recorded the error.
                            self.buffer.clear();
                            return;
                        }
                    } else {
                        Err(err)
                    }
                } else {
                    Err(err)
                }
            }
        };
        match write_result {
            Ok(()) => {
                tl.epoch_out_frames += frames;
                process_boundaries(shared, tl, out_rate_u32);
                self.buffer.drain(..whole);
            }
            Err(e) => self.handle_write_error(e, shared),
        }
    }
}

type OutputPair = (Option<Box<dyn Output>>, Option<Box<dyn OutputFactory>>);

fn output_thread(source: OutputSource, mut consumer: Consumer<i32>, shared: Arc<Shared>) {
    let (current, factory): OutputPair = match source {
        OutputSource::Fixed(o) => (Some(o), None),
        OutputSource::Factory(f) => (None, Some(f)),
    };
    let channels = current
        .as_ref()
        .map(|o| o.channels().max(1) as usize)
        .unwrap_or(2);
    let chunk_samples = CHUNK_FRAMES * channels;
    let fade_frames: u64 = if shared.fades_enabled {
        ((current.as_ref().map(|o| o.sample_rate()).unwrap_or(48_000) / 1000)
            * shared.fade_ms.max(1)) as u64
    } else {
        0
    };
    let mut tl = TimelineState {
        epoch_out_frames: 0,
        track_boundary_out_frame: 0,
        track_seek_base: 0,
        track_source_rate: current.as_ref().map(|o| o.sample_rate()).unwrap_or(0),
    };
    let mut sink = OutputSink {
        current,
        factory,
        channels,
        chunk_samples,
        buffer: Vec::with_capacity(chunk_samples),
        fade_frames,
        fade_in: FadeIn {
            remaining: 0,
            total: fade_frames,
        },
        reopen_failed: false,
    };
    // Epoch starts at 0 and only bumps from user commands; hardcoding the
    // initial value avoids missing the first bump if this thread is
    // scheduled after the controller has already processed a Play.
    let mut last_epoch: u64 = 0;
    let mut last_play_gen: u64 = 0;
    let mut prev_paused = false;
    let mut released_while_paused = false;
    let mut released_out_rate: u32 = 0;
    let mut released_channels: usize = 0;
    // DSP gain staging: starts at the configured volume (no startup
    // slew), ReplayGain slews in under the fade-in.
    let mut dsp = DspState {
        vol_db_current: f64::from_bits(shared.volume_target_db_bits.load(Ordering::SeqCst)),
        rg_current: 1.0,
        rng_state: 0x1234_5678_9ABC_DEF0,
        scratch_f64: Vec::new(),
        scratch_dsp: Vec::new(),
        eq_state: None,
        cf_state: None,
        eq_seen_gen: u64::MAX,
        eq_seen_rate: 0,
        eq_seen_channels: 0,
    };
    if let Some(o) = &sink.current {
        if let Ok(mut slot) = shared.opened_format.lock() {
            *slot = Some(OpenedFormat {
                source_rate: o.sample_rate(),
                out_rate: o.sample_rate(),
                channels: o.channels(),
                bits: o.bits_per_sample(),
            });
        }
        shared
            .output_rate
            .store(o.sample_rate() as u64, Ordering::SeqCst);
        shared
            .output_bit_perfect
            .store(o.is_bit_perfect(), Ordering::SeqCst);
        if let Ok(mut slot) = shared.output_backend.lock() {
            *slot = Some(o.backend_name());
        }
    }

    loop {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let epoch = shared.epoch.load(Ordering::SeqCst);
        if epoch != last_epoch {
            // Flush handshake: drop everything stale, reset position to
            // the seek target, then ack so the decode thread may proceed.
            // First, a short fade-out tail of the stale audio so the DAC
            // does not click on the discontinuity.
            if sink.fade_frames > 0 {
                let (mut tail, _) = collect_tail(
                    &sink.buffer,
                    &mut consumer,
                    sink.fade_frames as usize * sink.channels,
                    sink.channels,
                );
                if !tail.is_empty() {
                    let target_bits = sink
                        .current
                        .as_ref()
                        .map(|o| o.bits_per_sample())
                        .unwrap_or(16);
                    apply_dsp_to_tail(&mut tail, sink.channels, target_bits, &mut dsp);
                    apply_fade_out(&mut tail, sink.channels);
                    let write_err = sink
                        .current
                        .as_mut()
                        .and_then(|out| out.write_interleaved_i32(&tail).err());
                    if let Some(e) = write_err {
                        sink.handle_write_error(e, &shared);
                    }
                }
            }
            sink.buffer.clear();
            if let Ok(mut q) = shared.boundaries.lock() {
                q.clear();
            }
            shared.clear_pending_info();
            shared.clear_pending_transition();
            shared.format_drain.store(false, Ordering::SeqCst);
            // Wait for any in-flight guarded `producer.push` that passed its
            // epoch check before the bump so draining leaves zero stale samples.
            while shared.producer_in_push.load(Ordering::SeqCst)
                && !shared.shutdown.load(Ordering::SeqCst)
            {
                std::thread::yield_now();
            }
            while consumer.pop().is_ok() {}
            tl.epoch_out_frames = 0;
            tl.track_boundary_out_frame = 0;
            tl.track_seek_base = shared.seek_target.load(Ordering::SeqCst);
            shared
                .position_frames
                .store(tl.track_seek_base, Ordering::SeqCst);
            shared
                .output_ready
                .store(sink.current.is_some(), Ordering::SeqCst);
            shared.acked_epoch.store(epoch, Ordering::SeqCst);
            last_epoch = epoch;
            released_out_rate = 0;
            released_channels = 0;
            sink.reopen_failed = false;
            sink.fade_in.remaining = sink.fade_frames;
            continue;
        }
        let play_gen = shared.play_generation.load(Ordering::SeqCst);
        if play_gen != last_play_gen {
            last_play_gen = play_gen;
            sink.reopen_failed = false;
            if let Some(f) = sink.factory.as_mut() {
                f.reset_yield();
            }
        }
        // Stream-format change (new epoch-loaded track) or transparent reopen
        // after a recoverable write error / release. Deferred while paused so
        // held audio is not flushed early.
        if !shared.paused.load(Ordering::SeqCst) {
            if let Some(info) = shared.take_pending_info() {
                released_while_paused = false;
                sink.reopen_failed = false;
                tl.track_source_rate = info.sample_rate;
                let need_reopen = match &sink.current {
                    None => true,
                    Some(_) => shared
                        .opened_format
                        .lock()
                        .ok()
                        .and_then(|g| *g)
                        .map(|f| f.needs_reopen(info))
                        .unwrap_or(true),
                };
                if need_reopen {
                    sink.reopen(info, &shared);
                } else if let Ok(mut slot) = shared.opened_format.lock() {
                    if let Some(f) = slot.as_mut() {
                        f.source_rate = info.sample_rate;
                    }
                }
                shared.output_ready.store(true, Ordering::SeqCst);
            } else if sink.current.is_none() && sink.factory.is_some() && !sink.reopen_failed {
                let st = PlayerState::from_u8(shared.state.load(Ordering::SeqCst));
                if !matches!(st, PlayerState::Stopped | PlayerState::Ended) {
                    if let Some(info) = shared.current_info_for_epoch(epoch) {
                        let check_paused_fmt = released_while_paused && released_out_rate > 0;
                        released_while_paused = false;
                        if sink.open_fresh(info, &shared) {
                            if check_paused_fmt {
                                let new_rate =
                                    sink.current.as_ref().map(|o| o.sample_rate()).unwrap_or(0);
                                if new_rate != released_out_rate
                                    || sink.channels != released_channels
                                {
                                    shared.set_error(
                                        "reopened output format changed while paused".into(),
                                    );
                                    sink.release_current(&shared);
                                    sink.reopen_failed = true;
                                }
                            }
                            if !sink.reopen_failed {
                                released_out_rate = 0;
                                released_channels = 0;
                                shared.output_ready.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                }
            }
        }
        if sink.current.is_none() {
            if shared.format_drain.load(Ordering::SeqCst) {
                shared.clear_pending_transition();
                shared.format_drain.store(false, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        // Rebuild EQ/crossfeed states when config, rate, or channel count changed.
        {
            let gen = shared.eq_generation.load(Ordering::SeqCst);
            let rate = sink.current.as_ref().map(|o| o.sample_rate()).unwrap_or(0);
            if gen != dsp.eq_seen_gen
                || rate != dsp.eq_seen_rate
                || sink.channels != dsp.eq_seen_channels
            {
                let (bands, cf_cfg) = shared
                    .eq_config
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                dsp.eq_state = if bands.is_empty() || rate == 0 {
                    None
                } else {
                    Some(ParametricEq::new(rate as f64, &bands, sink.channels))
                };
                dsp.cf_state = match cf_cfg {
                    Some(c) if sink.channels == 2 && rate > 0 => {
                        Some(Crossfeed::new(rate as f64, &c))
                    }
                    _ => None,
                };
                dsp.eq_seen_gen = gen;
                dsp.eq_seen_rate = rate;
                dsp.eq_seen_channels = sink.channels;
            }
        }
        if sink.current.as_ref().is_some_and(|o| o.is_released()) {
            let paused_now = shared.paused.load(Ordering::SeqCst);
            let st = PlayerState::from_u8(shared.state.load(Ordering::SeqCst));
            if paused_now || matches!(st, PlayerState::Stopped | PlayerState::Ended) {
                if paused_now {
                    released_out_rate = sink.current.as_ref().map(|o| o.sample_rate()).unwrap_or(0);
                    released_channels = sink.channels;
                    released_while_paused = true;
                    prev_paused = true;
                }
                sink.release_current(&shared);
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        }
        if shared.paused.load(Ordering::SeqCst) {
            if !prev_paused {
                prev_paused = true;
                if sink.fade_frames > 0 {
                    // Fade out a short tail, then hold the remaining
                    // audio untouched in the buffer/ring for resume.
                    let (mut tail, consumed) = collect_tail(
                        &sink.buffer,
                        &mut consumer,
                        sink.fade_frames as usize * sink.channels,
                        sink.channels,
                    );
                    if !tail.is_empty() {
                        let target_bits = sink
                            .current
                            .as_ref()
                            .map(|o| o.bits_per_sample())
                            .unwrap_or(16);
                        apply_dsp_to_tail(&mut tail, sink.channels, target_bits, &mut dsp);
                        apply_fade_out(&mut tail, sink.channels);
                        let write_err = sink
                            .current
                            .as_mut()
                            .and_then(|out| out.write_interleaved_i32(&tail).err());
                        if let Some(e) = write_err {
                            sink.handle_write_error(e, &shared);
                            if sink.current.is_none() && sink.factory.is_some() {
                                released_while_paused = true;
                                released_out_rate = 0;
                                released_channels = 0;
                            }
                        } else {
                            let tail_frames = (tail.len() / sink.channels.max(1)) as u64;
                            tl.epoch_out_frames += tail_frames;
                            let out_rate = sink
                                .current
                                .as_ref()
                                .map(|o| o.sample_rate())
                                .unwrap_or(0);
                            process_boundaries(&shared, &mut tl, out_rate);
                        }
                    }
                    let n = consumed.min(sink.buffer.len());
                    sink.buffer.drain(..n);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        if prev_paused {
            prev_paused = false;
            sink.fade_in.remaining = sink.fade_frames;
        }
        match consumer.pop() {
            Ok(sample) => {
                sink.buffer.push(sample);
                if sink.buffer.len() >= sink.chunk_samples {
                    // Write only whole frames; retain any partial frame.
                    let whole = sink.buffer.len() / sink.channels * sink.channels;
                    sink.flush_chunk(whole, &mut dsp, &mut tl, &shared);
                }
            }
            Err(_) => {
                // Ring momentarily empty: flush only whole frames and
                // retain a partial frame tail (the producer pushes
                // sample-by-sample, so we may catch it mid-frame).
                let whole = sink.buffer.len() / sink.channels * sink.channels;
                if whole > 0 {
                    sink.flush_chunk(whole, &mut dsp, &mut tl, &shared);
                } else if sink.current.as_ref().is_some_and(|o| o.is_released()) {
                    // Released while momentarily waiting for decoded samples.
                    let old_rate = sink.current.as_ref().map(|o| o.sample_rate()).unwrap_or(0);
                    let old_channels = sink.channels;
                    let info = shared.current_info_for_epoch(shared.epoch.load(Ordering::SeqCst));
                    if sink.factory.is_some() {
                        sink.release_current(&shared);
                        if let Some(info) = info {
                            if sink.open_fresh(info, &shared) {
                                let new_rate =
                                    sink.current.as_ref().map(|o| o.sample_rate()).unwrap_or(0);
                                if new_rate != old_rate || sink.channels != old_channels {
                                    shared.set_error(
                                        "reopened output format changed after release".into(),
                                    );
                                    sink.release_current(&shared);
                                    sink.reopen_failed = true;
                                }
                            }
                        }
                    } else {
                        sink.handle_write_error(
                            "output device released to higher-priority requester".into(),
                            &shared,
                        );
                    }
                }
                let out_rate = sink.current.as_ref().map(|o| o.sample_rate()).unwrap_or(0);
                process_boundaries(&shared, &mut tl, out_rate);
                if shared.format_drain.load(Ordering::SeqCst)
                    && sink.buffer.len() < sink.channels
                    && consumer.is_empty()
                {
                    sink.buffer.clear();
                    if let Some(tr) = shared.take_pending_transition() {
                        sink.reopen_failed = false;
                        if sink.reopen(tr.info, &shared) {
                            tl.epoch_out_frames = 0;
                            tl.track_boundary_out_frame = 0;
                            tl.track_seek_base = tr.track_start.unwrap_or(0);
                            tl.track_source_rate = tr.info.sample_rate;
                            if shared.epoch.load(Ordering::SeqCst) == last_epoch {
                                shared
                                    .position_frames
                                    .store(tl.track_seek_base, Ordering::SeqCst);
                                shared
                                    .current_index
                                    .store(tr.index as u64, Ordering::SeqCst);
                                shared.set_current_info(last_epoch, tr.info);
                                shared
                                    .rg_target_gain_bits
                                    .store(tr.rg_gain.to_bits(), Ordering::SeqCst);
                            }
                            // Clear decode_eof BEFORE format_drain so the next
                            // iteration cannot mistake the freshly reopened
                            // Track 2 for EOF while decode_thread wakes up.
                            shared.decode_eof.store(false, Ordering::SeqCst);
                        }
                    }
                    shared.format_drain.store(false, Ordering::SeqCst);
                } else if shared.decode_eof.load(Ordering::SeqCst)
                    && consumer.is_empty()
                    && sink.buffer.len() < sink.channels
                    && !shared.gapless_loading.load(Ordering::SeqCst)
                    && !shared.format_drain.load(Ordering::SeqCst)
                {
                    shared.playback_finished.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Begin playing `path` as queue track `index` via a fresh epoch
/// (flush-flavoured load used by Play/PlayQueue/Next/Prev; gapless
/// auto-advance uses DecodeCommand::LoadGapless instead).
fn start_track(
    shared: &Shared,
    dec_tx: &crossbeam_channel::Sender<DecodeCommand>,
    item: QueueItem,
    index: usize,
) -> u64 {
    start_track_inner(shared, dec_tx, item, index, false)
}

fn start_track_inner(
    shared: &Shared,
    dec_tx: &crossbeam_channel::Sender<DecodeCommand>,
    item: QueueItem,
    index: usize,
    stay_paused: bool,
) -> u64 {
    shared.playback_finished.store(false, Ordering::SeqCst);
    shared.decode_eof.store(false, Ordering::SeqCst);
    shared.gapless_loading.store(false, Ordering::SeqCst);
    shared
        .seek_target
        .store(item.start.unwrap_or(0), Ordering::SeqCst);
    shared.play_generation.fetch_add(1, Ordering::SeqCst);
    let epoch = shared.bump_epoch();
    if stay_paused {
        let _ = dec_tx.send(DecodeCommand::SetPaused(true));
    } else {
        shared.paused.store(false, Ordering::SeqCst);
        let _ = dec_tx.send(DecodeCommand::SetPaused(false));
    }
    let _ = dec_tx.send(DecodeCommand::Load {
        path: item.path,
        epoch,
        start: item.start,
        end: item.end,
    });
    shared.current_index.store(index as u64, Ordering::SeqCst);
    epoch
}

fn shuffled_indices(len: usize, start: usize, rng: &mut u64) -> Vec<usize> {
    if *rng == 0 {
        *rng = 0x9E37_79B9_7F4A_7C15;
    }
    let start = if len == 0 { 0 } else { start.min(len - 1) };
    let mut rest: Vec<usize> = (0..len).filter(|&i| i != start).collect();
    let mut seed = *rng;
    for i in (1..rest.len()).rev() {
        // xorshift64*
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        let j = ((seed.wrapping_mul(0x2545F4914F6CDD1D) % (i as u64 + 1)) as usize).min(i);
        rest.swap(i, j);
    }
    *rng = seed;
    let mut out = Vec::with_capacity(len);
    if len > 0 {
        out.push(start);
        out.extend(rest);
    }
    out
}

fn build_order(len: usize, start: usize, shuffle: bool, rng: &mut u64) -> (Vec<usize>, usize) {
    let start = if len == 0 { 0 } else { start.min(len - 1) };
    if shuffle {
        (shuffled_indices(len, start, rng), 0)
    } else {
        ((0..len).collect(), start)
    }
}

fn sync_up_next_count(shared: &Shared, up_next: &VecDeque<usize>) {
    shared
        .up_next_count
        .store(up_next.len() as u64, Ordering::SeqCst);
}

/// Next queue index on advance: up-next first (leaving `order_pos` at the
/// resume point), else the next entry in playback order, wrapping only
/// for Repeat-All (reshuffling on wrap when shuffle is on).
#[allow(clippy::ptr_arg)] // wrap-around reshuffle reassigns the Vec
fn compute_advance(
    shared: &Shared,
    order: &mut Vec<usize>,
    order_pos: &mut usize,
    up_next: &mut VecDeque<usize>,
    in_up_next: &mut bool,
    rng: &mut u64,
) -> Option<usize> {
    if let Some(idx) = up_next.pop_front() {
        sync_up_next_count(shared, up_next);
        *in_up_next = true;
        // If the queued track is also next in order, consume it as the
        // order step so it is not played twice in a row on resume.
        if *order_pos + 1 < order.len() && order[*order_pos + 1] == idx {
            *order_pos += 1;
        }
        return Some(idx);
    }
    *in_up_next = false;
    if order.is_empty() {
        return None;
    }
    if *order_pos + 1 < order.len() {
        *order_pos += 1;
        return Some(order[*order_pos]);
    }
    if shared.repeat_mode.load(Ordering::SeqCst) == RepeatMode::All.to_u8() {
        if shared.shuffle.load(Ordering::SeqCst) {
            let len = order.len();
            // Pick a fresh random start on wrap instead of always pinning index 0.
            let next_start = if len > 1 {
                if *rng == 0 {
                    *rng = 0x9E37_79B9_7F4A_7C15;
                }
                let mut s = *rng;
                s ^= s >> 12;
                s ^= s << 25;
                s ^= s >> 27;
                *rng = s;
                let last = order.last().copied();
                let mut pick = (s.wrapping_mul(0x2545F4914F6CDD1D) % len as u64) as usize;
                if Some(pick) == last {
                    pick = (pick + 1) % len;
                }
                pick
            } else {
                0
            };
            *order = shuffled_indices(len, next_start, rng);
        }
        *order_pos = 0;
        return Some(order[0]);
    }
    None
}

/// Previous queue index: clears any up-next diversion and steps back in
/// playback order. `None` at the order start (caller restarts the track).
fn compute_prev(
    shared: &Shared,
    order: &mut [usize],
    order_pos: &mut usize,
    up_next: &mut VecDeque<usize>,
    in_up_next: &mut bool,
) -> Option<usize> {
    *in_up_next = false;
    up_next.clear();
    sync_up_next_count(shared, up_next);
    if *order_pos > 0 && !order.is_empty() && *order_pos < order.len() {
        *order_pos -= 1;
        Some(order[*order_pos])
    } else {
        None
    }
}

fn controller_thread(
    ui_rx: crossbeam_channel::Receiver<PlayerCommand>,
    dec_tx: crossbeam_channel::Sender<DecodeCommand>,
    dec_evt_rx: crossbeam_channel::Receiver<DecodeEvent>,
    shared: Arc<Shared>,
    decode_handle: std::thread::JoinHandle<()>,
    output_handle: std::thread::JoinHandle<()>,
) {
    let mut state = PlayerState::Stopped;
    let mut shutdown_requested = false;
    let mut queue: Vec<QueueItem> = Vec::new();
    let mut current_idx: usize = 0;
    let mut current_epoch: u64 = 0;
    let mut track_active = false;
    let mut order: Vec<usize> = Vec::new();
    let mut order_pos: usize = 0;
    let mut up_next: VecDeque<usize> = VecDeque::new();
    let mut in_up_next = false;
    let mut consecutive_failures: usize = 0;
    let mut rng_state: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);

    macro_rules! handle_decode_event {
        ($evt:expr) => {
            match $evt {
                DecodeEvent::SeekDone { epoch } => {
                    if epoch == current_epoch {
                        state = if shared.paused.load(Ordering::SeqCst) {
                            PlayerState::Paused
                        } else {
                            PlayerState::Playing
                        };
                    }
                }
                DecodeEvent::Failed { msg, epoch } => {
                    if epoch == current_epoch {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        let cap_hit = consecutive_failures >= queue.len().max(1);
                        let target = if !cap_hit && state != PlayerState::Stopped && !queue.is_empty() {
                            compute_advance(
                                &shared,
                                &mut order,
                                &mut order_pos,
                                &mut up_next,
                                &mut in_up_next,
                                &mut rng_state,
                            )
                        } else {
                            None
                        };
                        if let Some(idx) = target {
                            eprintln!("player: {msg} (skipping failed track {})", current_idx + 1);
                            current_idx = idx;
                            if state == PlayerState::Playing && track_active {
                                // Set gapless_loading BEFORE clearing playback_finished
                                // so output_thread cannot re-trip EOF in between.
                                shared.gapless_loading.store(true, Ordering::SeqCst);
                                shared.playback_finished.store(false, Ordering::SeqCst);
                                let _ = dec_tx.send(DecodeCommand::LoadGapless {
                                    path: queue[current_idx].path.clone(),
                                    index: current_idx,
                                    epoch: current_epoch,
                                    start: queue[current_idx].start,
                                    end: queue[current_idx].end,
                                });
                            } else {
                                track_active = false;
                                // A failure while paused (e.g. failed seek)
                                // must load the next track paused, not
                                // autoplay it.
                                let stay_paused = shared.paused.load(Ordering::SeqCst);
                                current_epoch = start_track_inner(
                                    &shared,
                                    &dec_tx,
                                    queue[current_idx].clone(),
                                    current_idx,
                                    stay_paused,
                                );
                                state = if stay_paused {
                                    PlayerState::Paused
                                } else {
                                    PlayerState::Playing
                                };
                            }
                        } else {
                            eprintln!("player: {msg}");
                            shared.set_last_error(msg);
                            shared.paused.store(false, Ordering::SeqCst);
                            let _ = dec_tx.send(DecodeCommand::SetPaused(false));
                            track_active = false;
                            consecutive_failures = 0;
                            state = PlayerState::Stopped;
                        }
                    }
                }
                DecodeEvent::Loaded { info, epoch } => {
                    if epoch == current_epoch {
                        consecutive_failures = 0;
                        track_active = true;
                        shared.set_current_info(epoch, info);
                        let rg = shared.compute_rg(info);
                        shared
                            .rg_target_gain_bits
                            .store(rg.to_bits(), Ordering::SeqCst);
                        shared.set_pending_info(info);
                    }
                }
                DecodeEvent::Ended { epoch } => {
                    if epoch == current_epoch && !queue.is_empty() {
                        consecutive_failures = 0;
                        if shared.repeat_mode.load(Ordering::SeqCst) == RepeatMode::One.to_u8() {
                            // Loop the current track gaplessly via LoadGapless so
                            // the tail buffered in the ring is never truncated.
                            shared.gapless_loading.store(true, Ordering::SeqCst);
                            shared.playback_finished.store(false, Ordering::SeqCst);
                            let _ = dec_tx.send(DecodeCommand::LoadGapless {
                                path: queue[current_idx].path.clone(),
                                index: current_idx,
                                epoch: current_epoch,
                                start: queue[current_idx].start,
                                end: queue[current_idx].end,
                            });
                        } else if let Some(idx) = compute_advance(
                            &shared,
                            &mut order,
                            &mut order_pos,
                            &mut up_next,
                            &mut in_up_next,
                            &mut rng_state,
                        ) {
                            current_idx = idx;
                            shared.gapless_loading.store(true, Ordering::SeqCst);
                            shared.playback_finished.store(false, Ordering::SeqCst);
                            let _ = dec_tx.send(DecodeCommand::LoadGapless {
                                path: queue[current_idx].path.clone(),
                                index: current_idx,
                                epoch: current_epoch,
                                start: queue[current_idx].start,
                                end: queue[current_idx].end,
                            });
                        }
                    }
                }
            }
        };
    }

    while !shutdown_requested {
        crossbeam_channel::select! {
            recv(ui_rx) -> msg => {
                match msg {
                    Ok(PlayerCommand::Play(path)) => {
                        shared.clear_last_error();
                        consecutive_failures = 0;
                        queue.clear();
                        queue.push(QueueItem::from(path));
                        current_idx = 0;
                            (order, order_pos) = build_order(
                                queue.len(),
                                current_idx,
                                shared.shuffle.load(Ordering::SeqCst),
                                &mut rng_state,
                            );
                            up_next.clear();
                            in_up_next = false;
                            sync_up_next_count(&shared, &up_next);
                        track_active = false;
                        current_epoch = start_track(&shared, &dec_tx, queue[0].clone(), 0);
                        state = PlayerState::Playing;
                    }
                    Ok(PlayerCommand::PlayQueue(paths)) => {
                        if !paths.is_empty() {
                            shared.clear_last_error();
                            consecutive_failures = 0;
                            queue = paths;
                            current_idx = 0;
                            (order, order_pos) = build_order(
                                queue.len(),
                                current_idx,
                                shared.shuffle.load(Ordering::SeqCst),
                                &mut rng_state,
                            );
                            up_next.clear();
                            in_up_next = false;
                            sync_up_next_count(&shared, &up_next);
                            track_active = false;
                            current_epoch = start_track(&shared, &dec_tx, queue[0].clone(), 0);
                            state = PlayerState::Playing;
                        }
                    }
                    Ok(PlayerCommand::LoadQueue(paths, index)) => {
                        // Cue a queue without playing: state stays
                        // Stopped, production paused, index visible to
                        // MPRIS/UI. Play/Restart starts it via start_track.
                        if index < paths.len() {
                            shared.clear_last_error();
                            consecutive_failures = 0;
                            queue = paths;
                            current_idx = index;
                            (order, order_pos) = build_order(
                                queue.len(),
                                current_idx,
                                shared.shuffle.load(Ordering::SeqCst),
                                &mut rng_state,
                            );
                            up_next.clear();
                            in_up_next = false;
                            sync_up_next_count(&shared, &up_next);
                            track_active = false;
                            shared.playback_finished.store(false, Ordering::SeqCst);
                            shared.decode_eof.store(false, Ordering::SeqCst);
                            shared.gapless_loading.store(false, Ordering::SeqCst);
                            shared
                                .seek_target
                                .store(queue[index].start.unwrap_or(0), Ordering::SeqCst);
                            current_epoch = shared.bump_epoch();
                            shared.paused.store(true, Ordering::SeqCst);
                            let _ = dec_tx.send(DecodeCommand::SetPaused(true));
                            let _ = dec_tx.send(DecodeCommand::Load {
                                path: queue[index].path.clone(),
                                epoch: current_epoch,
                                start: queue[index].start,
                                end: queue[index].end,
                            });
                            shared
                                .current_index
                                .store(index as u64, Ordering::SeqCst);
                            state = PlayerState::Stopped;
                        }
                    }
                    Ok(PlayerCommand::UpdateQueue(paths, index)) => {
                        if index < paths.len() {
                            let delta = index as isize - current_idx as isize;
                            queue = paths;
                            current_idx = index;
                            shared.current_index.store(index as u64, Ordering::SeqCst);
                            (order, order_pos) = build_order(
                                queue.len(),
                                current_idx,
                                shared.shuffle.load(Ordering::SeqCst),
                                &mut rng_state,
                            );
                            up_next.clear();
                            in_up_next = false;
                            sync_up_next_count(&shared, &up_next);
                            if delta != 0 {
                                if let Ok(mut q) = shared.boundaries.lock() {
                                    for b in q.iter_mut() {
                                        b.index = (b.index as isize + delta).max(0) as usize;
                                    }
                                }
                            }
                        }
                    }
                    Ok(PlayerCommand::PlayQueueAt(paths, index)) => {
                        if index < paths.len() {
                            shared.clear_last_error();
                            consecutive_failures = 0;
                            queue = paths;
                            current_idx = index;
                            (order, order_pos) = build_order(
                                queue.len(),
                                current_idx,
                                shared.shuffle.load(Ordering::SeqCst),
                                &mut rng_state,
                            );
                            up_next.clear();
                            in_up_next = false;
                            sync_up_next_count(&shared, &up_next);
                            track_active = false;
                            current_epoch = start_track(&shared, &dec_tx, queue[index].clone(), index);
                            state = PlayerState::Playing;
                        }
                    }
                    Ok(PlayerCommand::Restart) => {
                        if !queue.is_empty() {
                            shared.clear_last_error();
                            consecutive_failures = 0;
                            track_active = false;
                            current_epoch = start_track(
                                &shared,
                                &dec_tx,
                                queue[current_idx].clone(),
                                current_idx,
                            );
                            state = PlayerState::Playing;
                        }
                    }
                    Ok(PlayerCommand::Next) => {
                        if !queue.is_empty() {
                            consecutive_failures = 0;
                            if let Some(idx) = compute_advance(
                                &shared,
                                &mut order,
                                &mut order_pos,
                                &mut up_next,
                                &mut in_up_next,
                                &mut rng_state,
                            ) {
                                shared.clear_last_error();
                                current_idx = idx;
                                track_active = false;
                                current_epoch = start_track(
                                    &shared,
                                    &dec_tx,
                                    queue[current_idx].clone(),
                                    current_idx,
                                );
                                state = PlayerState::Playing;
                            }
                        }
                    }
                    Ok(PlayerCommand::Prev) => {
                        if !queue.is_empty() {
                            shared.clear_last_error();
                            consecutive_failures = 0;
                            let target = compute_prev(
                                &shared,
                                &mut order,
                                &mut order_pos,
                                &mut up_next,
                                &mut in_up_next,
                            )
                            .unwrap_or(current_idx);
                            current_idx = target;
                            track_active = false;
                            current_epoch = start_track(
                                &shared,
                                &dec_tx,
                                queue[current_idx].clone(),
                                current_idx,
                            );
                            state = PlayerState::Playing;
                        }
                    }
                    Ok(PlayerCommand::Pause) => {
                        if state == PlayerState::Playing {
                            shared.paused.store(true, Ordering::SeqCst);
                            let _ = dec_tx.send(DecodeCommand::SetPaused(true));
                            state = PlayerState::Paused;
                        }
                    }
                    Ok(PlayerCommand::Resume) => {
                        if state == PlayerState::Paused {
                            shared.paused.store(false, Ordering::SeqCst);
                            let _ = dec_tx.send(DecodeCommand::SetPaused(false));
                            state = PlayerState::Playing;
                        }
                    }
                    Ok(PlayerCommand::Seek(frames)) => {
                        if state != PlayerState::Stopped {
                            consecutive_failures = 0;
                            let audible = shared.current_index.load(Ordering::SeqCst) as usize;
                            if audible < queue.len() && audible != current_idx {
                                // A gapless preload already moved `current_idx`
                                // ahead while the previous track is still audible.
                                // Reload the audible track at the requested target
                                // so index, metadata, RG, and audio stay aligned.
                                current_idx = audible;
                                let stay_paused = shared.paused.load(Ordering::SeqCst);
                                let mut item = queue[audible].clone();
                                item.start = Some(frames);
                                track_active = false;
                                current_epoch = start_track_inner(
                                    &shared,
                                    &dec_tx,
                                    item,
                                    audible,
                                    stay_paused,
                                );
                                state = if stay_paused {
                                    PlayerState::Paused
                                } else {
                                    PlayerState::Seeking
                                };
                            } else {
                                shared.playback_finished.store(false, Ordering::SeqCst);
                                shared.decode_eof.store(false, Ordering::SeqCst);
                                shared.gapless_loading.store(false, Ordering::SeqCst);
                                shared.seek_target.store(frames, Ordering::SeqCst);
                                current_epoch = shared.bump_epoch();
                                // Same track, new epoch: re-tag its info so
                                // epoch-gated reopen paths keep working.
                                if let Ok(mut slot) = shared.current_info.lock() {
                                    if let Some((_, info)) = *slot {
                                        *slot = Some((current_epoch, info));
                                    }
                                }
                                let _ = dec_tx.send(DecodeCommand::Seek {
                                    frames,
                                    epoch: current_epoch,
                                });
                                if !shared.paused.load(Ordering::SeqCst) {
                                    state = PlayerState::Seeking;
                                }
                            }
                        }
                    }
                    Ok(PlayerCommand::Stop) => {
                        shared.clear_last_error();
                        consecutive_failures = 0;
                        track_active = false;
                        shared.playback_finished.store(false, Ordering::SeqCst);
                        shared.decode_eof.store(false, Ordering::SeqCst);
                        shared.gapless_loading.store(false, Ordering::SeqCst);
                        shared.seek_target.store(0, Ordering::SeqCst);
                        current_epoch = shared.bump_epoch();
                        shared.paused.store(false, Ordering::SeqCst);
                        let _ = dec_tx.send(DecodeCommand::SetPaused(false));
                        let _ = dec_tx.send(DecodeCommand::Stop { epoch: current_epoch });
                        shared.current_index.store(u64::MAX, Ordering::SeqCst);
                        up_next.clear();
                        in_up_next = false;
                        sync_up_next_count(&shared, &up_next);
                        state = PlayerState::Stopped;
                    }
                    Ok(PlayerCommand::SetVolumeDb(db)) => {
                        if db.is_finite() || db == f64::NEG_INFINITY {
                            let clamped = if db == f64::NEG_INFINITY {
                                db
                            } else {
                                db.min(24.0)
                            };
                            shared
                                .volume_target_db_bits
                                .store(clamped.to_bits(), Ordering::SeqCst);
                        }
                    }
                    Ok(PlayerCommand::SetRepeat(mode)) => {
                        shared.repeat_mode.store(mode.to_u8(), Ordering::SeqCst);
                    }
                    Ok(PlayerCommand::SetShuffle(on)) => {
                        shared.shuffle.store(on, Ordering::SeqCst);
                        if !queue.is_empty() {
                            // Rebuild around the resume point: the interrupted
                            // queue track while an up-next diversion plays,
                            // else the current track.
                            let anchor = if in_up_next && order_pos < order.len() {
                                order[order_pos]
                            } else {
                                current_idx.min(queue.len() - 1)
                            };
                            (order, order_pos) =
                                build_order(queue.len(), anchor, on, &mut rng_state);
                        }
                    }
                    Ok(PlayerCommand::QueueNext(idx)) => {
                        if idx < queue.len() {
                            up_next.push_back(idx);
                            sync_up_next_count(&shared, &up_next);
                        }
                    }
                    Ok(PlayerCommand::ClearUpNext) => {
                        up_next.clear();
                        sync_up_next_count(&shared, &up_next);
                    }
                    Ok(PlayerCommand::SetReplayGain(mode, preamp_db)) => {
                        if let Ok(mut slot) = shared.rg_settings.lock() {
                            *slot = (mode, preamp_db);
                        }
                        if let Ok(slot) = shared.current_info.lock() {
                            if let Some((_, info)) = *slot {
                                let rg = replaygain_linear(
                                    info.replaygain_track_db,
                                    info.replaygain_album_db,
                                    info.replaygain_peak,
                                    preamp_db,
                                    mode,
                                );
                                shared
                                    .rg_target_gain_bits
                                    .store(rg.to_bits(), Ordering::SeqCst);
                            }
                        }
                        if let Ok(mut q) = shared.boundaries.lock() {
                            for b in q.iter_mut() {
                                b.rg_gain = replaygain_linear(
                                    b.info.replaygain_track_db,
                                    b.info.replaygain_album_db,
                                    b.info.replaygain_peak,
                                    preamp_db,
                                    mode,
                                );
                            }
                        }
                    }
                    Ok(PlayerCommand::SetEq(bands)) => {
                        if let Ok(mut slot) = shared.eq_config.lock() {
                            slot.0 = bands;
                        }
                        shared.eq_generation.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(PlayerCommand::SetCrossfeed(cfg)) => {
                        if let Ok(mut slot) = shared.eq_config.lock() {
                            slot.1 = cfg;
                        }
                        shared.eq_generation.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(PlayerCommand::Shutdown) | Err(_) => {
                        shutdown_requested = true;
                    }
                }
            }
            recv(dec_evt_rx) -> msg => {
                if let Ok(evt) = msg {
                    handle_decode_event!(evt);
                }
                while let Ok(evt) = dec_evt_rx.try_recv() {
                    handle_decode_event!(evt);
                }
            }
            // 20 ms tick for finished/error checks below (wakes immediately on event).
            default(Duration::from_millis(20)) => {}
        }

        // Drain any decode events queued behind the one that woke us
        // (e.g. a Loaded just before Ended) before tick transitions.
        while let Ok(evt) = dec_evt_rx.try_recv() {
            handle_decode_event!(evt);
        }

        if let Some(e) = shared.take_error() {
            eprintln!("player: output error: {e}");
            shared.set_last_error(e);
            shared.gapless_loading.store(false, Ordering::SeqCst);
            shared.format_drain.store(false, Ordering::SeqCst);
            current_epoch = shared.bump_epoch();
            shared.paused.store(false, Ordering::SeqCst);
            let _ = dec_tx.send(DecodeCommand::SetPaused(false));
            let _ = dec_tx.send(DecodeCommand::Stop {
                epoch: current_epoch,
            });
            state = PlayerState::Stopped;
        }
        if (state == PlayerState::Playing || state == PlayerState::Seeking)
            && shared.playback_finished.load(Ordering::SeqCst)
        {
            state = PlayerState::Ended;
        }
        shared.state.store(state.to_u8(), Ordering::SeqCst);
    }

    let _ = dec_tx.send(DecodeCommand::Shutdown);
    shared.shutdown.store(true, Ordering::SeqCst);
    let _ = decode_handle.join();
    let _ = output_handle.join();
}

#[derive(Clone, Debug)]
pub struct PlayerConfig {
    /// 5 ms fade-in/out at transport discontinuities (play, pause,
    /// resume, seek, stop) to suppress clicks. Never applied between
    /// gapless tracks. Default on.
    pub fades_enabled: bool,
    pub fade_ms: u32,
    /// Software volume in dB applied in the DSP path (0 = bypass).
    pub volume_db: f64,
    pub replaygain_mode: ReplayGainMode,
    pub replaygain_preamp_db: f64,
    /// Parametric EQ bands (empty = bypass).
    pub eq_bands: Vec<EqBand>,
    /// Stereo crossfeed (None = bypass).
    pub crossfeed: Option<CrossfeedConfig>,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            fades_enabled: true,
            fade_ms: 5,
            volume_db: 0.0,
            replaygain_mode: ReplayGainMode::Off,
            replaygain_preamp_db: 0.0,
            eq_bands: Vec::new(),
            crossfeed: None,
        }
    }
}

/// Transport player owning the three engine threads. Send commands from
/// any thread; poll [`Player::state`] / [`Player::position_frames`].
pub struct Player {
    cmd_tx: crossbeam_channel::Sender<PlayerCommand>,
    shared: Arc<Shared>,
    controller: Option<std::thread::JoinHandle<()>>,
}

impl Player {
    pub fn new(output: Box<dyn Output>) -> Self {
        Self::with_config(output, PlayerConfig::default())
    }

    pub fn with_config(output: Box<dyn Output>, config: PlayerConfig) -> Self {
        Self::with_source(OutputSource::Fixed(output), config)
    }

    /// Player whose output is (re)opened by `factory` whenever a track's
    /// format (rate/channels/bits) differs from the current output.
    /// Same-format gapless tracks keep the existing output untouched.
    pub fn with_factory(factory: Box<dyn OutputFactory>, config: PlayerConfig) -> Self {
        Self::with_source(OutputSource::Factory(factory), config)
    }

    fn with_source(source: OutputSource, config: PlayerConfig) -> Self {
        let shared = Arc::new(Shared::new(
            config.fades_enabled,
            config.fade_ms,
            config.replaygain_mode,
            config.replaygain_preamp_db,
        ));
        let init_vol = if config.volume_db.is_finite() {
            config.volume_db.min(24.0)
        } else if config.volume_db == f64::NEG_INFINITY {
            config.volume_db
        } else {
            0.0
        };
        shared
            .volume_target_db_bits
            .store(init_vol.to_bits(), Ordering::SeqCst);
        if let Ok(mut slot) = shared.eq_config.lock() {
            *slot = (config.eq_bands.clone(), config.crossfeed);
        }
        let (producer, consumer) = RingBuffer::new(RING_CAPACITY);
        let (ui_tx, ui_rx) = crossbeam_channel::unbounded();
        let (dec_tx, dec_rx) = crossbeam_channel::unbounded();
        let (evt_tx, evt_rx) = crossbeam_channel::unbounded();

        let out_shared = Arc::clone(&shared);
        let output_handle = std::thread::spawn(move || {
            output_thread(source, consumer, out_shared);
        });
        let dec_shared = Arc::clone(&shared);
        let decode_handle = std::thread::spawn(move || {
            decode_thread(producer, dec_rx, evt_tx, dec_shared);
        });
        let ctrl_shared = Arc::clone(&shared);
        let controller = std::thread::spawn(move || {
            controller_thread(
                ui_rx,
                dec_tx,
                evt_rx,
                ctrl_shared,
                decode_handle,
                output_handle,
            );
        });

        Self {
            cmd_tx: ui_tx,
            shared,
            controller: Some(controller),
        }
    }

    pub fn play(&self, path: impl Into<PathBuf>) {
        let _ = self.cmd_tx.send(PlayerCommand::Play(path.into()));
    }
    pub fn play_queue(&self, paths: Vec<PathBuf>) {
        let items = paths.into_iter().map(QueueItem::from).collect();
        let _ = self.cmd_tx.send(PlayerCommand::PlayQueue(items));
    }
    pub fn play_queue_at(&self, paths: Vec<PathBuf>, index: usize) {
        let items = paths.into_iter().map(QueueItem::from).collect();
        let _ = self.cmd_tx.send(PlayerCommand::PlayQueueAt(items, index));
    }
    pub fn play_queue_items(&self, items: Vec<QueueItem>, index: usize) {
        let _ = self.cmd_tx.send(PlayerCommand::PlayQueueAt(items, index));
    }
    /// Cue a queue at `index` without playing (used at app startup so
    /// MPRIS/media keys and the UI see the first track immediately).
    pub fn load_queue(&self, paths: Vec<PathBuf>, index: usize) {
        let items = paths.into_iter().map(QueueItem::from).collect();
        let _ = self.cmd_tx.send(PlayerCommand::LoadQueue(items, index));
    }
    pub fn load_queue_items(&self, items: Vec<QueueItem>, index: usize) {
        let _ = self.cmd_tx.send(PlayerCommand::LoadQueue(items, index));
    }
    /// Update the queued items and current index without interrupting playback.
    pub fn update_queue_items(&self, items: Vec<QueueItem>, current_index: usize) {
        let _ = self
            .cmd_tx
            .send(PlayerCommand::UpdateQueue(items, current_index));
    }
    /// (Re)start the current queue track from the beginning.
    pub fn restart(&self) {
        let _ = self.cmd_tx.send(PlayerCommand::Restart);
    }
    /// Sample rate the output device was actually negotiated at
    /// (0 = not opened yet). Differs from the source rate when the
    /// resampler is engaged.
    pub fn output_rate(&self) -> u32 {
        self.shared.output_rate.load(Ordering::SeqCst) as u32
    }
    /// Whether the current output is a direct hardware path with no
    /// hidden conversions (ALSA `hw:`), as opposed to shared mode.
    pub fn output_is_bit_perfect(&self) -> bool {
        self.shared.output_bit_perfect.load(Ordering::SeqCst)
    }
    /// Active output backend label (`"ALSA"`, `"PipeWire"`, `"PulseAudio"`),
    /// or `None` when no output is open.
    pub fn output_backend(&self) -> Option<&'static str> {
        self.shared
            .output_backend
            .lock()
            .ok()
            .and_then(|slot| *slot)
    }
    pub fn next(&self) {
        let _ = self.cmd_tx.send(PlayerCommand::Next);
    }
    pub fn prev(&self) {
        let _ = self.cmd_tx.send(PlayerCommand::Prev);
    }
    /// Index of the track currently audible (updated at gapless
    /// boundaries by the output thread), or None when stopped/none.
    pub fn current_index(&self) -> Option<usize> {
        let v = self.shared.current_index.load(Ordering::SeqCst);
        if v == u64::MAX {
            None
        } else {
            Some(v as usize)
        }
    }
    pub fn pause(&self) {
        let _ = self.cmd_tx.send(PlayerCommand::Pause);
    }
    pub fn resume(&self) {
        let _ = self.cmd_tx.send(PlayerCommand::Resume);
    }
    pub fn stop(&self) {
        let _ = self.cmd_tx.send(PlayerCommand::Stop);
    }
    pub fn seek(&self, frames: u64) {
        let _ = self.cmd_tx.send(PlayerCommand::Seek(frames));
    }
    /// Software volume in dB (slew-limited in the output thread;
    /// 0 dB with ReplayGain off is the bit-perfect bypass).
    pub fn set_volume_db(&self, db: f64) {
        let _ = self.cmd_tx.send(PlayerCommand::SetVolumeDb(db));
    }
    /// Current target volume in dB (e.g. after an MPRIS `SetVolume`).
    pub fn volume_db(&self) -> f64 {
        f64::from_bits(self.shared.volume_target_db_bits.load(Ordering::SeqCst))
    }
    pub fn set_repeat(&self, mode: RepeatMode) {
        let _ = self.cmd_tx.send(PlayerCommand::SetRepeat(mode));
    }
    pub fn repeat_mode(&self) -> RepeatMode {
        RepeatMode::from_u8(self.shared.repeat_mode.load(Ordering::SeqCst))
    }
    pub fn set_shuffle(&self, on: bool) {
        let _ = self.cmd_tx.send(PlayerCommand::SetShuffle(on));
    }
    pub fn shuffle(&self) -> bool {
        self.shared.shuffle.load(Ordering::SeqCst)
    }
    /// Play the queue item at `queue_index` after the current track
    /// (started immediately on Next/advance; FIFO for repeated calls).
    pub fn queue_next(&self, queue_index: usize) {
        let _ = self.cmd_tx.send(PlayerCommand::QueueNext(queue_index));
    }
    pub fn clear_up_next(&self) {
        let _ = self.cmd_tx.send(PlayerCommand::ClearUpNext);
    }
    pub fn up_next_count(&self) -> usize {
        self.shared.up_next_count.load(Ordering::SeqCst) as usize
    }
    pub fn set_replaygain(&self, mode: ReplayGainMode, preamp_db: f64) {
        let _ = self
            .cmd_tx
            .send(PlayerCommand::SetReplayGain(mode, preamp_db));
    }
    pub fn set_eq(&self, bands: Vec<EqBand>) {
        let _ = self.cmd_tx.send(PlayerCommand::SetEq(bands));
    }
    pub fn set_crossfeed(&self, config: Option<CrossfeedConfig>) {
        let _ = self.cmd_tx.send(PlayerCommand::SetCrossfeed(config));
    }
    pub fn state(&self) -> PlayerState {
        PlayerState::from_u8(self.shared.state.load(Ordering::SeqCst))
    }
    pub fn position_frames(&self) -> u64 {
        self.shared.position_frames.load(Ordering::SeqCst)
    }
    /// Stream info of the currently loaded track, once known.
    pub fn current_info(&self) -> Option<StreamInfo> {
        self.shared
            .current_info
            .lock()
            .ok()
            .and_then(|slot| slot.map(|(_, info)| info))
    }
    /// Most recent decode or output error message, cleared on next transport action.
    pub fn last_error(&self) -> Option<String> {
        self.shared
            .last_error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }
    /// Poll until `target` is reached or `timeout` elapses.
    pub fn wait_for_state(&self, target: PlayerState, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.state() == target {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.state() == target
    }
    pub fn shutdown(mut self) {
        self.request_shutdown();
    }
    fn request_shutdown(&mut self) {
        if let Some(handle) = self.controller.take() {
            let _ = self.cmd_tx.send(PlayerCommand::Shutdown);
            let _ = handle.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.request_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::SymphoniaDecoder;
    use crate::output::NullOutput;
    use std::io::Cursor;
    use symphonia::core::io::MediaSource;

    fn wav16_stereo(frames: usize) -> Vec<u8> {
        wav16_stereo_offset(frames, 0)
    }

    fn wav16_stereo_offset(frames: usize, offset: usize) -> Vec<u8> {
        let data: Vec<u8> = (0..frames * 2)
            .flat_map(|i| (((i + offset) % 30_000) as i16).to_le_bytes())
            .collect();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&48000u32.to_le_bytes());
        out.extend_from_slice(&(48000u32 * 4).to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    fn write_temp_wav(frames: usize, tag: &str) -> PathBuf {
        write_temp_wav_offset(frames, tag, 0)
    }

    fn write_temp_wav_offset(frames: usize, tag: &str, offset: usize) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "muktosur-engine-test-{}-{tag}-{frames}.wav",
            std::process::id()
        ));
        std::fs::write(&path, wav16_stereo_offset(frames, offset)).unwrap();
        path
    }

    fn expected_i32(sample_index: usize) -> i32 {
        (((sample_index % 30_000) as i16) as i32) << 16
    }

    /// Output whose first write blocks until released, so tests can issue
    /// transport commands at a deterministic point mid-playback.
    struct GatedOutput {
        recorded: Arc<Mutex<Vec<i32>>>,
        entered: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        written_frames: Arc<AtomicU64>,
        channels: u16,
    }

    impl Output for GatedOutput {
        fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
            self.recorded.lock().unwrap().extend_from_slice(samples);
            self.entered.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.written_frames.fetch_add(
                (samples.len() / self.channels.max(1) as usize) as u64,
                Ordering::SeqCst,
            );
            Ok(())
        }
        fn frames_written(&self) -> u64 {
            self.written_frames.load(Ordering::SeqCst)
        }
        fn channels(&self) -> u16 {
            self.channels
        }
    }

    fn wait_flag(flag: &AtomicBool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if flag.load(Ordering::SeqCst) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        flag.load(Ordering::SeqCst)
    }

    fn test_player(output: Box<dyn Output>) -> Player {
        Player::with_config(
            output,
            PlayerConfig {
                fades_enabled: false,
                fade_ms: 5,
                ..Default::default()
            },
        )
    }

    #[test]
    fn plays_to_completion_counting_frames() {
        let source: Box<dyn MediaSource + Send> = Box::new(Cursor::new(wav16_stereo(20_000)));
        let decoder = SymphoniaDecoder::open_source(source, Some("wav")).unwrap();
        let mut out = NullOutput::new(2);
        let stats = play_stream(decoder, &mut out).unwrap();
        assert_eq!(stats.frames_played, 20_000);
        assert_eq!(stats.info.sample_rate, 48_000);
        assert_eq!(stats.info.channels, 2);
    }

    #[test]
    fn seek_flushes_stale_audio_then_plays_from_target() {
        let path = write_temp_wav(48_000, "seek");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let gated = GatedOutput {
            recorded: Arc::clone(&recorded),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
        };
        let player = test_player(Box::new(gated));
        player.play(&path);

        // Output is now blocked inside its first write (chunk 0 recorded).
        assert!(
            wait_flag(&entered, Duration::from_secs(5)),
            "output entered first write"
        );
        let epoch_before = player.shared.acked_epoch.load(Ordering::SeqCst);
        player.seek(20_000);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            player.shared.acked_epoch.load(Ordering::SeqCst),
            epoch_before,
            "flush must not ack while output is blocked in write"
        );

        release.store(true, Ordering::SeqCst);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "reaches Ended (state={:?})",
            player.state()
        );
        // Position settles at the full length after the seek.
        let deadline = Instant::now() + Duration::from_secs(5);
        while player.position_frames() != 48_000 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(player.position_frames(), 48_000);
        player.shutdown();

        let rec = recorded.lock().unwrap();
        // Recording = a contiguous prefix from frame 0 (however much was
        // written before the flush) followed by contiguous audio from
        // the seek target (frame 20,000 = sample 40,000) to the end.
        let post_seek = 96_000 - 40_000;
        assert!(rec.len() > post_seek, "prefix plus post-seek audio");
        let prefix_len = rec.len() - post_seek;
        for (i, &v) in rec[..prefix_len].iter().enumerate() {
            assert_eq!(v, expected_i32(i), "prefix sample {i}");
        }
        for (k, &v) in rec[prefix_len..].iter().enumerate() {
            assert_eq!(v, expected_i32(40_000 + k), "post-seek sample {k}");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn pause_holds_position_and_resume_completes() {
        let path = write_temp_wav(48_000, "pause");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let gated = GatedOutput {
            recorded: Arc::clone(&recorded),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
        };
        let player = test_player(Box::new(gated));
        player.play(&path);
        assert!(wait_flag(&entered, Duration::from_secs(5)));
        player.pause();
        // Wait until the controller has actually paused before releasing
        // the gate; otherwise the output may write more chunks first.
        assert!(
            player.wait_for_state(PlayerState::Paused, Duration::from_secs(5)),
            "reaches Paused"
        );
        let len_at_gate = recorded.lock().unwrap().len();
        release.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            recorded.lock().unwrap().len(),
            len_at_gate,
            "no further audio written while paused"
        );

        player.resume();
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "completes after resume"
        );
        assert_eq!(recorded.lock().unwrap().len(), 48_000 * 2);
        player.shutdown();
        std::fs::remove_file(&path).ok();
    }

    struct RecordingOutput {
        recorded: Arc<Mutex<Vec<i32>>>,
        written_frames: Arc<AtomicU64>,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
    }

    impl Output for RecordingOutput {
        fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
            self.recorded.lock().unwrap().extend_from_slice(samples);
            self.written_frames.fetch_add(
                (samples.len() / self.channels.max(1) as usize) as u64,
                Ordering::SeqCst,
            );
            Ok(())
        }
        fn frames_written(&self) -> u64 {
            self.written_frames.load(Ordering::SeqCst)
        }
        fn channels(&self) -> u16 {
            self.channels
        }
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }
        fn bits_per_sample(&self) -> u16 {
            self.bits_per_sample
        }
    }

    #[test]
    fn fade_out_ramps_down() {
        let mut s: Vec<i32> = [1000, 2000, 3000, 4000]
            .iter()
            .flat_map(|v| [v << 16, v << 16])
            .collect();
        apply_fade_out(&mut s, 2);
        let lefts: Vec<i32> = s.iter().step_by(2).map(|v| v >> 16).collect();
        assert_eq!(lefts, vec![1000, 1500, 1500, 1000]);
    }

    #[test]
    fn fade_in_ramps_first_frames() {
        let path = write_temp_wav(48_000, "fade");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_out = RecordingOutput {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        let player = Player::with_config(Box::new(rec_out), PlayerConfig::default());
        player.play(&path);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "reaches Ended (state={:?})",
            player.state()
        );
        player.shutdown();

        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 96_000);
        for f in [0usize, 1, 2, 3, 100, 239, 240, 241] {
            let gain = if f < 240 { f as f64 / 240.0 } else { 1.0 };
            let expected = (expected_i32(2 * f) as f64 * gain) as i32;
            assert_eq!(rec[2 * f], expected, "frame {f}");
        }
        std::fs::remove_file(&path).ok();
    }

    struct RecordingFactory {
        recorded: Arc<Mutex<Vec<i32>>>,
        written_frames: Arc<AtomicU64>,
        opens: Arc<AtomicU64>,
    }

    impl OutputFactory for RecordingFactory {
        fn open(&mut self, info: StreamInfo) -> Result<Box<dyn Output>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(RecordingOutput {
                recorded: Arc::clone(&self.recorded),
                written_frames: Arc::clone(&self.written_frames),
                channels: info.channels,
                sample_rate: info.sample_rate,
                bits_per_sample: info.bits_per_sample,
            }))
        }
    }

    #[test]
    fn gapless_queue_plays_tracks_contiguously() {
        let t1 = write_temp_wav_offset(48_000, "gap1", 0);
        let t2 = write_temp_wav_offset(48_000, "gap2", 100_000);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(AtomicU64::new(0));
        let factory = RecordingFactory {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            opens: Arc::clone(&opens),
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                fade_ms: 5,
                ..Default::default()
            },
        );
        player.play_queue(vec![t1.clone(), t2.clone()]);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(15)),
            "queue plays to Ended (state={:?})",
            player.state()
        );
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            while player.current_index() != Some(1) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(player.current_index(), Some(1));
        assert_eq!(
            opens.load(Ordering::SeqCst),
            1,
            "same-format gapless track must not reopen the output"
        );
        player.shutdown();

        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 192_000, "no silence inserted between tracks");
        for i in 0..96_000 {
            assert_eq!(rec[i], expected_i32(i), "track 1 sample {i}");
        }
        for i in 0..96_000 {
            let expected = (((i + 100_000) % 30_000) as i32) << 16;
            assert_eq!(rec[96_000 + i], expected, "track 2 sample {i}");
        }
        std::fs::remove_file(&t1).ok();
        std::fs::remove_file(&t2).ok();
    }

    #[test]
    fn resampler_converts_44100_to_48000_and_flushes() {
        let mut w = ResamplerWrapper::new(44_100, 48_000, 2).unwrap();
        let frames = 44_100usize;
        let mut input: Vec<i32> = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / 44_100.0).sin()
                * 0.5
                * 2147483648.0) as i32;
            input.push(v);
            input.push(v);
        }
        let mut out: Vec<i32> = Vec::new();
        let mut pos = 0;
        while pos < input.len() {
            let end = (pos + 8192 * 2).min(input.len());
            w.stage.extend_from_slice(&input[pos..end]);
            pos = end;
            w.process_stage(false, &mut out).unwrap();
        }
        w.process_stage(true, &mut out).unwrap();
        let out_frames = out.len() / 2;
        assert!(
            (out_frames as i64 - 48_000).abs() <= 3,
            "expected ~48000 output frames, got {out_frames}"
        );
        // t=1ms -> frame 48: sin(2π·440·0.001)·0.5 ≈ 0.184
        let v1 = out[48 * 2] as f64 / 2147483648.0;
        assert!((v1 - 0.184).abs() < 0.02, "sample at 1ms = {v1}");
        // t=10ms -> frame 480: sin(2π·440·0.01)·0.5 ≈ 0.294
        let v10 = out[480 * 2] as f64 / 2147483648.0;
        assert!((v10 - 0.294).abs() < 0.02, "sample at 10ms = {v10}");
    }

    #[test]
    fn volume_minus_6db_halves_samples() {
        let path = write_temp_wav(48_000, "vol");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_out = RecordingOutput {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        let player = Player::with_config(
            Box::new(rec_out),
            PlayerConfig {
                fades_enabled: false,
                volume_db: -6.020599913,
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "reaches Ended (state={:?})",
            player.state()
        );
        player.shutdown();

        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 96_000);
        for i in 0..96_000 {
            let src = expected_i32(i) as f64;
            let got = rec[i] as f64;
            assert!(
                (got - src * 0.5).abs() < 4.0 * 65536.0,
                "sample {i}: got {got}, expected ≈{}",
                src * 0.5
            );
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn cue_ranges_play_gaplessly() {
        let path = write_temp_wav_offset(48_000, "cue", 0);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_out = RecordingOutput {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        let player = test_player(Box::new(rec_out));
        let items = vec![
            QueueItem {
                path: path.clone(),
                start: Some(10_000),
                end: Some(20_000),
            },
            QueueItem {
                path: path.clone(),
                start: Some(30_000),
                end: Some(40_000),
            },
        ];
        player.play_queue_items(items, 0);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(15)),
            "reaches Ended (state={:?})",
            player.state()
        );
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            while player.current_index() != Some(1) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(player.current_index(), Some(1));
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            while player.position_frames() != 40_000 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(player.position_frames(), 40_000);
        player.shutdown();

        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 40_000, "two 10k-frame ranges, nothing inserted");
        for i in 0..20_000 {
            assert_eq!(rec[i], expected_i32(20_000 + i), "range 1 sample {i}");
        }
        for i in 0..20_000 {
            assert_eq!(
                rec[20_000 + i],
                expected_i32(60_000 + i),
                "range 2 sample {i}"
            );
        }
        std::fs::remove_file(&path).ok();
    }

    fn write_temp_sine(tag: &str, freq: f64, left_only: bool) -> PathBuf {
        let frames = 48_000usize;
        let mut data: Vec<u8> = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let v = ((2.0 * std::f64::consts::PI * freq * i as f64 / 48_000.0).sin()
                * 0.25
                * 32767.0) as i16;
            data.extend_from_slice(&v.to_le_bytes());
            data.extend_from_slice(&(if left_only { 0 } else { v }).to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&48000u32.to_le_bytes());
        out.extend_from_slice(&(48000u32 * 4).to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        let path = std::env::temp_dir().join(format!(
            "muktosur-engine-test-{}-{tag}.wav",
            std::process::id()
        ));
        std::fs::write(&path, out).unwrap();
        path
    }

    fn channel_rms(samples: &[i32], channel: usize) -> f64 {
        let vals: Vec<f64> = samples
            .iter()
            .skip(channel)
            .step_by(2)
            .map(|v| *v as f64 / 2147483648.0)
            .collect();
        let tail = &vals[vals.len() / 2..];
        let mean_sq = tail.iter().map(|v| v * v).sum::<f64>() / tail.len() as f64;
        mean_sq.sqrt()
    }

    #[test]
    fn eq_boosts_center_frequency() {
        let path = write_temp_sine("eq", 1000.0, false);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_out = RecordingOutput {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        let player = Player::with_config(
            Box::new(rec_out),
            PlayerConfig {
                fades_enabled: false,
                eq_bands: vec![EqBand::peaking(1000.0, 1.0, 6.020599913)],
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)));
        player.shutdown();
        let rec = recorded.lock().unwrap();
        let rms = channel_rms(&rec, 0);
        // Input sine amp 0.25 -> RMS 0.1768; +6 dB at center -> ≈0.3536.
        assert!(
            (rms - 0.3536).abs() < 0.02,
            "EQ boosted RMS expected ≈0.354, got {rms}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn crossfeed_creates_opposite_channel_signal() {
        let path = write_temp_sine("cf", 100.0, true);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_out = RecordingOutput {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        let player = Player::with_config(
            Box::new(rec_out),
            PlayerConfig {
                fades_enabled: false,
                crossfeed: Some(CrossfeedConfig::medium()),
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)));
        player.shutdown();
        let rec = recorded.lock().unwrap();
        let (l, r) = (channel_rms(&rec, 0), channel_rms(&rec, 1));
        assert!((l - 0.1768).abs() < 0.035, "L RMS ≈0.177, got {l}");
        assert!(
            r > l * 0.35 && r < l * 0.65,
            "R crossfeed RMS ≈0.5·L, got R={r} L={l}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn failed_load_ends_stopped() {
        let player = test_player(Box::new(NullOutput::new(2)));
        player.play("/nonexistent/muktosur-test-nope.wav");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(player.state(), PlayerState::Stopped);
        player.shutdown();
    }

    fn write_temp_wav_fmt(
        frames: usize,
        sample_rate: u32,
        channels: u16,
        tag: &str,
        offset: usize,
    ) -> PathBuf {
        let data: Vec<u8> = (0..frames * channels as usize)
            .flat_map(|i| (((i + offset) % 30_000) as i16).to_le_bytes())
            .collect();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        let byte_rate = sample_rate * channels as u32 * 2;
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        let path = std::env::temp_dir().join(format!(
            "muktosur-engine-test-{}-{tag}-{sample_rate}-{channels}.wav",
            std::process::id()
        ));
        std::fs::write(&path, out).unwrap();
        path
    }

    type RecordedStreams = Arc<Mutex<Vec<(StreamInfo, Vec<i32>)>>>;

    struct MultiRecordingFactory {
        streams: RecordedStreams,
        gate_first_write: Option<Arc<AtomicBool>>,
        entered_first_write: Option<Arc<AtomicBool>>,
    }

    impl OutputFactory for MultiRecordingFactory {
        fn open(&mut self, info: StreamInfo) -> Result<Box<dyn Output>> {
            let mut list = self.streams.lock().unwrap();
            let idx = list.len();
            list.push((info, Vec::new()));
            let gate = if idx == 0 {
                self.gate_first_write.clone()
            } else {
                None
            };
            let entered = if idx == 0 {
                self.entered_first_write.clone()
            } else {
                None
            };
            Ok(Box::new(MultiStreamOut {
                streams: Arc::clone(&self.streams),
                idx,
                info,
                written_frames: 0,
                gate,
                entered,
            }))
        }
    }

    struct MultiStreamOut {
        streams: RecordedStreams,
        idx: usize,
        info: StreamInfo,
        written_frames: u64,
        gate: Option<Arc<AtomicBool>>,
        entered: Option<Arc<AtomicBool>>,
    }

    impl Output for MultiStreamOut {
        fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
            if let Some(entered) = &self.entered {
                entered.store(true, Ordering::SeqCst);
            }
            if let Some(gate) = self.gate.take() {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !gate.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            self.streams.lock().unwrap()[self.idx]
                .1
                .extend_from_slice(samples);
            self.written_frames += (samples.len() / self.info.channels.max(1) as usize) as u64;
            Ok(())
        }
        fn frames_written(&self) -> u64 {
            self.written_frames
        }
        fn channels(&self) -> u16 {
            self.info.channels
        }
        fn sample_rate(&self) -> u32 {
            self.info.sample_rate
        }
        fn bits_per_sample(&self) -> u16 {
            self.info.bits_per_sample
        }
    }

    #[test]
    fn gapless_format_change_drains_first_track_before_reopening() {
        // Track 1: 48 kHz stereo; Track 2: 44.1 kHz mono.
        // Gate the first write so decode_thread hits EOF on Track 1 and
        // starts LoadGapless while Track 1 still has samples in the ring.
        let t1 = write_temp_wav_fmt(32_000, 48_000, 2, "fmt1", 0);
        let t2 = write_temp_wav_fmt(16_000, 44_100, 1, "fmt2", 50_000);
        let streams = Arc::new(Mutex::new(Vec::new()));
        let release = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let factory = MultiRecordingFactory {
            streams: Arc::clone(&streams),
            gate_first_write: Some(Arc::clone(&release)),
            entered_first_write: Some(Arc::clone(&entered)),
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play_queue(vec![t1.clone(), t2.clone()]);
        assert!(wait_flag(&entered, Duration::from_secs(5)));
        // Give decode_thread plenty of time to finish Track 1 and stage Track 2.
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            streams.lock().unwrap().len(),
            1,
            "must not reopen output while Track 1 is still buffered"
        );
        assert_eq!(
            player.current_info().map(|i| i.sample_rate),
            Some(48_000),
            "current_info must stay on Track 1 until boundary"
        );

        release.store(true, Ordering::SeqCst);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "reaches Ended (state={:?})",
            player.state()
        );
        assert_eq!(player.current_index(), Some(1));
        assert_eq!(player.current_info().map(|i| i.sample_rate), Some(44_100));
        player.shutdown();

        let recorded = streams.lock().unwrap();
        assert_eq!(recorded.len(), 2, "reopened once for Track 2");
        assert_eq!(recorded[0].0.sample_rate, 48_000);
        assert_eq!(recorded[0].0.channels, 2);
        assert_eq!(recorded[0].1.len(), 32_000 * 2);
        for (i, &v) in recorded[0].1.iter().enumerate() {
            assert_eq!(v, expected_i32(i), "track 1 sample {i}");
        }
        assert_eq!(recorded[1].0.sample_rate, 44_100);
        assert_eq!(recorded[1].0.channels, 1);
        assert_eq!(recorded[1].1.len(), 16_000);
        for (i, &v) in recorded[1].1.iter().enumerate() {
            assert_eq!(v, expected_i32(50_000 + i), "track 2 sample {i}");
        }
        std::fs::remove_file(&t1).ok();
        std::fs::remove_file(&t2).ok();
    }

    #[test]
    fn gapless_boundary_defers_info_and_replaygain_until_crossed() {
        let shared = Shared::new(false, 5, ReplayGainMode::Track, 0.0);
        let info1 = StreamInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            replaygain_track_db: Some(0.0),
            replaygain_album_db: None,
            replaygain_peak: None,
        };
        let info2 = StreamInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            replaygain_track_db: Some(-6.020599913),
            replaygain_album_db: None,
            replaygain_peak: None,
        };
        *shared.current_info.lock().unwrap() = Some((shared.epoch.load(Ordering::SeqCst), info1));
        shared
            .rg_target_gain_bits
            .store(1.0f64.to_bits(), Ordering::SeqCst);
        shared.boundaries.lock().unwrap().push_back(BoundaryEntry {
            index: 1,
            frame: 10_000,
            track_start: None,
            info: info2,
            rg_gain: shared.compute_rg(info2),
        });
        let mut tl = TimelineState {
            epoch_out_frames: 8_192,
            track_boundary_out_frame: 0,
            track_seek_base: 0,
            track_source_rate: 48_000,
        };
        process_boundaries(&shared, &mut tl, 48_000);
        assert_eq!(shared.current_info.lock().unwrap().unwrap().1, info1);
        assert_eq!(
            f64::from_bits(shared.rg_target_gain_bits.load(Ordering::SeqCst)),
            1.0
        );
        assert_eq!(shared.position_frames.load(Ordering::SeqCst), 8_192);

        tl.epoch_out_frames = 12_000;
        process_boundaries(&shared, &mut tl, 48_000);
        assert_eq!(shared.current_info.lock().unwrap().unwrap().1, info2);
        assert!(
            (f64::from_bits(shared.rg_target_gain_bits.load(Ordering::SeqCst)) - 0.5).abs() < 1e-6
        );
        assert_eq!(shared.current_index.load(Ordering::SeqCst), 1);
        assert_eq!(shared.position_frames.load(Ordering::SeqCst), 2_000);
    }

    struct FixedRateFactory {
        out_rate: u32,
        recorded: Arc<Mutex<Vec<i32>>>,
        written_frames: Arc<AtomicU64>,
        opens: Arc<AtomicU64>,
    }

    impl OutputFactory for FixedRateFactory {
        fn open(&mut self, info: StreamInfo) -> Result<Box<dyn Output>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(RecordingOutput {
                recorded: Arc::clone(&self.recorded),
                written_frames: Arc::clone(&self.written_frames),
                channels: info.channels,
                sample_rate: self.out_rate,
                bits_per_sample: info.bits_per_sample,
            }))
        }
    }

    #[test]
    fn resampler_positions_and_gapless_boundaries_stay_at_source_rate() {
        let t1 = write_temp_wav_fmt(22_050, 44_100, 2, "res1", 0);
        let t2 = write_temp_wav_fmt(22_050, 44_100, 2, "res2", 40_000);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let opens = Arc::new(AtomicU64::new(0));
        let factory = FixedRateFactory {
            out_rate: 48_000,
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            opens: Arc::clone(&opens),
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play_queue(vec![t1.clone(), t2.clone()]);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(15)),
            "reaches Ended (state={:?})",
            player.state()
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while player.current_index() != Some(1) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(player.current_index(), Some(1));
        assert_eq!(
            opens.load(Ordering::SeqCst),
            1,
            "same source rate should keep resampled output open gaplessly"
        );
        let pos = player.position_frames();
        assert!(
            (pos as i64 - 22_050).abs() <= 10,
            "position_frames should be in source frames (~22050), got {pos}"
        );
        player.shutdown();

        let rec = recorded.lock().unwrap();
        let total_out_frames = rec.len() / 2;
        assert!(
            (total_out_frames as i64 - 48_000).abs() <= 8,
            "two 0.5s 44.1k tracks resampled to 48k should produce ~48000 frames, got {total_out_frames}"
        );
        std::fs::remove_file(&t1).ok();
        std::fs::remove_file(&t2).ok();
    }

    struct FailingOnceFactory {
        opens: Arc<AtomicU64>,
        fail_open_on_second: bool,
        failed: Arc<AtomicBool>,
        recorded: Arc<Mutex<Vec<i32>>>,
        written_frames: Arc<AtomicU64>,
    }

    impl OutputFactory for FailingOnceFactory {
        fn open(&mut self, info: StreamInfo) -> Result<Box<dyn Output>> {
            let n = self.opens.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(Box::new(FailingAfterOneWriteOutput {
                    writes: 0,
                    failed: Arc::clone(&self.failed),
                    recorded: Arc::clone(&self.recorded),
                    channels: info.channels,
                    sample_rate: info.sample_rate,
                    bits_per_sample: info.bits_per_sample,
                }))
            } else if n == 1 && self.fail_open_on_second {
                Err("device temporarily absent".into())
            } else {
                Ok(Box::new(RecordingOutput {
                    recorded: Arc::clone(&self.recorded),
                    written_frames: Arc::clone(&self.written_frames),
                    channels: info.channels,
                    sample_rate: info.sample_rate,
                    bits_per_sample: info.bits_per_sample,
                }))
            }
        }
    }

    struct FailingAfterOneWriteOutput {
        writes: usize,
        failed: Arc<AtomicBool>,
        recorded: Arc<Mutex<Vec<i32>>>,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
    }

    impl Output for FailingAfterOneWriteOutput {
        fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
            self.writes += 1;
            if self.writes >= 2 {
                self.failed.store(true, Ordering::SeqCst);
                Err("simulated device disconnect".into())
            } else {
                self.recorded.lock().unwrap().extend_from_slice(samples);
                Ok(())
            }
        }
        fn frames_written(&self) -> u64 {
            0
        }
        fn channels(&self) -> u16 {
            self.channels
        }
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }
        fn bits_per_sample(&self) -> u16 {
            self.bits_per_sample
        }
    }

    #[test]
    fn output_error_auto_reopens_and_continues() {
        let path = write_temp_wav(24_000, "err_auto");
        let opens = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = FailingOnceFactory {
            opens: Arc::clone(&opens),
            fail_open_on_second: false,
            failed: Arc::clone(&failed),
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(wait_flag(&failed, Duration::from_secs(5)));
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "auto-reopens and finishes without stopping (state={:?})",
            player.state()
        );
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 24_000 * 2);
        for (i, &v) in rec.iter().enumerate() {
            assert_eq!(v, expected_i32(i), "sample {i}");
        }
        player.shutdown();
        std::fs::remove_file(&path).ok();
    }

    /// Output that accepts exactly `FAIL_AFTER_FRAMES` frames in total
    /// (across however many writes the sink happens to make — chunk sizes
    /// vary with ring timing), then errors. `frames_written` accounts
    /// accepted frames accurately, like the real backends now do.
    struct PartialFailOutput {
        frames: Arc<AtomicU64>,
        recorded: Arc<Mutex<Vec<i32>>>,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
    }

    impl Output for PartialFailOutput {
        fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
            const FAIL_AFTER_FRAMES: u64 = 8192 + 1000;
            let ch = self.channels.max(1) as usize;
            let total_before = self.frames.load(Ordering::SeqCst);
            if total_before >= FAIL_AFTER_FRAMES {
                return Err("simulated disconnect".into());
            }
            let room = (FAIL_AFTER_FRAMES - total_before) as usize;
            let accept = (room * ch).min(samples.len());
            self.recorded
                .lock()
                .unwrap()
                .extend_from_slice(&samples[..accept]);
            self.frames
                .fetch_add((accept / ch) as u64, Ordering::SeqCst);
            if accept < samples.len() {
                Err("simulated disconnect mid-chunk".into())
            } else {
                Ok(())
            }
        }
        fn frames_written(&self) -> u64 {
            self.frames.load(Ordering::SeqCst)
        }
        fn channels(&self) -> u16 {
            self.channels
        }
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }
        fn bits_per_sample(&self) -> u16 {
            self.bits_per_sample
        }
    }

    struct PartialThenRecordingFactory {
        opens: Arc<AtomicU64>,
        recorded: Arc<Mutex<Vec<i32>>>,
        second_rate: u32,
    }

    impl OutputFactory for PartialThenRecordingFactory {
        fn open(&mut self, info: StreamInfo) -> Result<Box<dyn Output>> {
            if self.opens.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(Box::new(PartialFailOutput {
                    frames: Arc::new(AtomicU64::new(0)),
                    recorded: Arc::clone(&self.recorded),
                    channels: info.channels,
                    sample_rate: info.sample_rate,
                    bits_per_sample: info.bits_per_sample,
                }))
            } else {
                Ok(Box::new(RecordingOutput {
                    recorded: Arc::clone(&self.recorded),
                    written_frames: Arc::new(AtomicU64::new(0)),
                    channels: info.channels,
                    sample_rate: self.second_rate,
                    bits_per_sample: info.bits_per_sample,
                }))
            }
        }
    }

    #[test]
    fn output_partial_write_retries_only_tail() {
        let path = write_temp_wav(24_000, "err_partial");
        let opens = Arc::new(AtomicU64::new(0));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = PartialThenRecordingFactory {
            opens: Arc::clone(&opens),
            recorded: Arc::clone(&recorded),
            second_rate: 48_000,
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "reopens mid-chunk and finishes (state={:?})",
            player.state()
        );
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        let rec = recorded.lock().unwrap();
        // Accepted prefix must not be replayed: exact sample sequence.
        assert_eq!(rec.len(), 24_000 * 2);
        for (i, &v) in rec.iter().enumerate() {
            assert_eq!(v, expected_i32(i), "sample {i}");
        }
        player.shutdown();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn output_reopen_rate_change_drops_tail_but_continues() {
        let path = write_temp_wav(24_000, "err_ratechange");
        let opens = Arc::new(AtomicU64::new(0));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = PartialThenRecordingFactory {
            opens: Arc::clone(&opens),
            recorded: Arc::clone(&recorded),
            second_rate: 22_050,
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "rate-change reopen drops the tail but keeps playing (state={:?})",
            player.state()
        );
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        let rec = recorded.lock().unwrap();
        // Chunks before the failure plus the accepted prefix are exact;
        // the rest is resampled audio on the new-rate output (length not
        // asserted), but playback did not stop.
        let prefix = (8192 + 1000) * 2;
        assert!(rec.len() > prefix, "audio continued after the drop");
        for (i, &v) in rec[..prefix].iter().enumerate() {
            assert_eq!(v, expected_i32(i), "prefix sample {i}");
        }
        player.shutdown();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn output_error_resets_output_so_restart_recovers() {
        let path = write_temp_wav(24_000, "err_recover");
        let opens = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = FailingOnceFactory {
            opens: Arc::clone(&opens),
            fail_open_on_second: true,
            failed: Arc::clone(&failed),
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(wait_flag(&failed, Duration::from_secs(5)));
        assert!(
            player.wait_for_state(PlayerState::Stopped, Duration::from_secs(5)),
            "stops when auto-reopen fails (state={:?})",
            player.state()
        );
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        recorded.lock().unwrap().clear();
        player.restart();
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "restart reopens fresh output and finishes (state={:?})",
            player.state()
        );
        assert!(
            player.last_error().is_none(),
            "last_error clears on restart"
        );
        assert_eq!(opens.load(Ordering::SeqCst), 3);
        assert_eq!(recorded.lock().unwrap().len(), 24_000 * 2);
        player.shutdown();
        std::fs::remove_file(&path).ok();
    }

    fn expected_offset_i32(sample_index: usize, offset: usize) -> i32 {
        (((sample_index + offset) % 30_000) as i16 as i32) << 16
    }

    fn wait_recorded_len(recorded: &Mutex<Vec<i32>>, min: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if recorded.lock().unwrap().len() >= min {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        recorded.lock().unwrap().len() >= min
    }

    fn recording_player(recorded: Arc<Mutex<Vec<i32>>>) -> Player {
        let rec_out = RecordingOutput {
            recorded,
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        Player::with_config(
            Box::new(rec_out),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        )
    }

    #[test]
    fn build_order_identity_and_shuffle_properties() {
        let mut rng = 42u64;
        let (ord, pos) = build_order(5, 2, false, &mut rng);
        assert_eq!(ord, vec![0, 1, 2, 3, 4]);
        assert_eq!(pos, 2);
        let (ord, pos) = build_order(5, 2, true, &mut rng);
        assert_eq!(pos, 0);
        assert_eq!(ord[0], 2);
        let mut sorted = ord.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4]);
        let (ord, _) = build_order(0, 0, true, &mut rng);
        assert!(ord.is_empty());
    }

    #[test]
    fn compute_advance_up_next_resume_and_no_double_play() {
        let shared = Shared::new(false, 5, ReplayGainMode::Off, 0.0);
        let mut order = vec![0, 1, 2];
        let mut pos = 0usize;
        let mut up: VecDeque<usize> = VecDeque::new();
        let mut in_up = false;
        let mut rng = 7u64;
        let adv =
            |order: &mut Vec<usize>,
             pos: &mut usize,
             up: &mut VecDeque<usize>,
             in_up: &mut bool,
             rng: &mut u64| { compute_advance(&shared, order, pos, up, in_up, rng) };
        assert_eq!(
            adv(&mut order, &mut pos, &mut up, &mut in_up, &mut rng),
            Some(1)
        );
        assert!(!in_up);
        // Queue the next-in-order track: plays once, resume continues past it.
        up.push_back(2);
        assert_eq!(
            adv(&mut order, &mut pos, &mut up, &mut in_up, &mut rng),
            Some(2)
        );
        assert!(in_up);
        assert_eq!(
            adv(&mut order, &mut pos, &mut up, &mut in_up, &mut rng),
            None
        );
        assert!(!in_up);
    }

    #[test]
    fn repeat_one_loops_same_track() {
        let path = write_temp_wav(12_000, "repeat_one");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let player = recording_player(Arc::clone(&recorded));
        player.set_repeat(RepeatMode::One);
        player.play(&path);
        assert!(
            wait_recorded_len(&recorded, 48_000, Duration::from_secs(10)),
            "two full plays recorded (len={})",
            recorded.lock().unwrap().len()
        );
        player.stop();
        player.shutdown();
        let rec = recorded.lock().unwrap();
        // The repeat seek flushes buffered-but-unwritten audio (same
        // semantics as a user seek), and decode races ahead to EOF, so
        // each play in the recording may be truncated to a prefix.
        // Restart signature: pattern value drops to 0 from anything but
        // the natural 29999->0 wrap of the underlying test pattern.
        let mut first_restart = None;
        let mut last_restart = None;
        for i in 1..rec.len() {
            if rec[i] == 0 && (rec[i - 1] >> 16) != 29_999 {
                if first_restart.is_none() {
                    first_restart = Some(i);
                }
                last_restart = Some(i);
            }
        }
        let first = first_restart.expect("repeat-one restarted the track at least once");
        let last = last_restart.unwrap();
        for i in 0..first {
            assert_eq!(rec[i], expected_i32(i), "first play prefix sample {i}");
        }
        for j in 0..(rec.len() - last).min(16_000) {
            assert_eq!(rec[last + j], expected_i32(j), "restarted play sample {j}");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn repeat_all_wraps_queue() {
        let t1 = write_temp_wav_offset(12_000, "repall1", 0);
        let t2 = write_temp_wav_offset(12_000, "repall2", 15_000);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let player = recording_player(Arc::clone(&recorded));
        player.set_repeat(RepeatMode::All);
        player.play_queue(vec![t1.clone(), t2.clone()]);
        assert!(
            wait_recorded_len(&recorded, 72_000, Duration::from_secs(10)),
            "t1+t2+t1 recorded (len={})",
            recorded.lock().unwrap().len()
        );
        player.stop();
        player.shutdown();
        let rec = recorded.lock().unwrap();
        for i in 0..24_000 {
            assert_eq!(rec[i], expected_offset_i32(i, 0), "pass1 t1 sample {i}");
            assert_eq!(
                rec[24_000 + i],
                expected_offset_i32(i, 15_000),
                "t2 sample {i}"
            );
            assert_eq!(
                rec[48_000 + i],
                expected_offset_i32(i, 0),
                "wrapped t1 sample {i}"
            );
        }
        std::fs::remove_file(&t1).ok();
        std::fs::remove_file(&t2).ok();
    }

    #[test]
    fn shuffle_plays_full_permutation() {
        let offsets = [0usize, 7_500, 15_000, 22_500];
        let paths: Vec<PathBuf> = offsets
            .iter()
            .enumerate()
            .map(|(k, &off)| write_temp_wav_offset(6_000, &format!("shuf{k}"), off))
            .collect();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let player = recording_player(Arc::clone(&recorded));
        player.set_shuffle(true);
        player.play_queue(paths.clone());
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "shuffled queue finishes (state={:?})",
            player.state()
        );
        player.shutdown();
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 48_000);
        let mut seen = Vec::new();
        for seg in 0..4 {
            let base = seg * 12_000;
            let found = offsets
                .iter()
                .find(|&&off| (0..12_000).all(|i| rec[base + i] == expected_offset_i32(i, off)))
                .unwrap_or_else(|| panic!("segment {seg} matches no source track"));
            seen.push(*found);
        }
        assert_eq!(seen[0], 0, "starting track plays first under shuffle");
        let mut sorted = seen.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, offsets.to_vec(), "every track played exactly once");
        for p in &paths {
            std::fs::remove_file(p).ok();
        }
    }

    #[test]
    fn up_next_interrupts_then_resumes_order() {
        // Long tracks (200k frames > ring capacity) + gated output make
        // the interleaving deterministic: decode cannot reach EOF of
        // track 0 while the first write is gated.
        let t0 = write_temp_wav_offset(200_000, "next0", 0);
        let t1 = write_temp_wav_offset(200_000, "next1", 7_500);
        let t2 = write_temp_wav_offset(200_000, "next2", 15_000);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let gated = GatedOutput {
            recorded: Arc::clone(&recorded),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
        };
        let player = test_player(Box::new(gated));
        player.play_queue(vec![t0.clone(), t1.clone(), t2.clone()]);
        assert!(
            wait_flag(&entered, Duration::from_secs(5)),
            "output entered first write"
        );
        player.queue_next(2);
        // Let the controller process QueueNext before unblocking output.
        let deadline = Instant::now() + Duration::from_secs(5);
        while player.up_next_count() != 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(player.up_next_count(), 1);
        release.store(true, Ordering::SeqCst);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(20)),
            "queue finishes (state={:?})",
            player.state()
        );
        player.shutdown();
        let rec = recorded.lock().unwrap();
        // Order: t0, t2 (up-next), t1 (resume), then t2 again in normal
        // order — queued tracks remain in the playlist order.
        assert_eq!(rec.len(), 200_000 * 2 * 4);
        for i in 0..4_000 {
            assert_eq!(rec[i], expected_offset_i32(i, 0), "t0 sample {i}");
            let b2 = 400_000 + i;
            assert_eq!(
                rec[b2],
                expected_offset_i32(i, 15_000),
                "t2-upnext sample {i}"
            );
            let b1 = 800_000 + i;
            assert_eq!(rec[b1], expected_offset_i32(i, 7_500), "t1 sample {i}");
            let b2b = 1_200_000 + i;
            assert_eq!(
                rec[b2b],
                expected_offset_i32(i, 15_000),
                "t2-in-order sample {i}"
            );
        }
        std::fs::remove_file(&t0).ok();
        std::fs::remove_file(&t1).ok();
        std::fs::remove_file(&t2).ok();
    }

    #[test]
    fn failed_load_sets_last_error_and_update_queue_shifts_index() {
        let path = write_temp_wav(24_000, "upd_q");
        let player = test_player(Box::new(NullOutput::new(2)));
        player.play("/nonexistent/muktosur-test-nope.wav");
        std::thread::sleep(Duration::from_millis(200));
        assert!(player.last_error().is_some());

        let items = vec![QueueItem::from(path.clone()), QueueItem::from(path.clone())];
        player.load_queue_items(items, 1);
        std::thread::sleep(Duration::from_millis(100));
        assert!(player.last_error().is_none());
        assert_eq!(player.current_index(), Some(1));

        player.update_queue_items(vec![QueueItem::from(path.clone())], 0);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(player.current_index(), Some(0));
        player.shutdown();
        std::fs::remove_file(&path).ok();
    }

    struct ReleasableOutput {
        release_flag: Arc<AtomicBool>,
        drop_flag: Arc<AtomicBool>,
        first_write_flag: Arc<AtomicBool>,
        events: Arc<Mutex<Vec<&'static str>>>,
        recorded: Arc<Mutex<Vec<i32>>>,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
        bit_perfect: bool,
        auto_release_after_first_write: bool,
        writes: usize,
    }

    impl Output for ReleasableOutput {
        fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
            if self.is_released() {
                return Err("released".into());
            }
            self.writes += 1;
            self.recorded.lock().unwrap().extend_from_slice(samples);
            self.first_write_flag.store(true, Ordering::SeqCst);
            if self.auto_release_after_first_write && self.writes == 1 {
                self.release_flag.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
        fn frames_written(&self) -> u64 {
            0
        }
        fn channels(&self) -> u16 {
            self.channels
        }
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }
        fn bits_per_sample(&self) -> u16 {
            self.bits_per_sample
        }
        fn is_bit_perfect(&self) -> bool {
            self.bit_perfect
        }
        fn is_released(&self) -> bool {
            self.bit_perfect && self.release_flag.load(Ordering::SeqCst)
        }
    }

    impl Drop for ReleasableOutput {
        fn drop(&mut self) {
            if self.bit_perfect {
                self.drop_flag.store(true, Ordering::SeqCst);
                self.events.lock().unwrap().push("drop_hw");
            }
        }
    }

    struct ReleasableFactory {
        opens: Arc<AtomicU64>,
        reset_yields: Arc<AtomicU64>,
        release_flag: Arc<AtomicBool>,
        drop_flag: Arc<AtomicBool>,
        first_write_flag: Arc<AtomicBool>,
        reservation_released: Arc<AtomicBool>,
        events: Arc<Mutex<Vec<&'static str>>>,
        recorded: Arc<Mutex<Vec<i32>>>,
        auto_release_after_first_write: bool,
    }

    impl OutputFactory for ReleasableFactory {
        fn open(&mut self, info: StreamInfo) -> Result<Box<dyn Output>> {
            let n = self.opens.fetch_add(1, Ordering::SeqCst) + 1;
            let bit_perfect = n == 1;
            self.events.lock().unwrap().push(if bit_perfect {
                "open_hw"
            } else {
                "open_fallback"
            });
            Ok(Box::new(ReleasableOutput {
                release_flag: Arc::clone(&self.release_flag),
                drop_flag: Arc::clone(&self.drop_flag),
                first_write_flag: Arc::clone(&self.first_write_flag),
                events: Arc::clone(&self.events),
                recorded: Arc::clone(&self.recorded),
                channels: info.channels,
                sample_rate: info.sample_rate,
                bits_per_sample: info.bits_per_sample,
                bit_perfect,
                auto_release_after_first_write: self.auto_release_after_first_write && n == 1,
                writes: 0,
            }))
        }

        fn release_reservation(&mut self) {
            self.reservation_released.store(true, Ordering::SeqCst);
            self.events.lock().unwrap().push("release_reservation");
        }

        fn reset_yield(&mut self) {
            self.reset_yields.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn request_release_mid_playback_drops_immediately_and_reopens() {
        let path = write_temp_wav(24_000, "rel_mid");
        let opens = Arc::new(AtomicU64::new(0));
        let reset_yields = Arc::new(AtomicU64::new(0));
        let release_flag = Arc::new(AtomicBool::new(false));
        let drop_flag = Arc::new(AtomicBool::new(false));
        let first_write_flag = Arc::new(AtomicBool::new(false));
        let reservation_released = Arc::new(AtomicBool::new(false));
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = ReleasableFactory {
            opens: Arc::clone(&opens),
            reset_yields: Arc::clone(&reset_yields),
            release_flag: Arc::clone(&release_flag),
            drop_flag: Arc::clone(&drop_flag),
            first_write_flag: Arc::clone(&first_write_flag),
            reservation_released: Arc::clone(&reservation_released),
            events: Arc::clone(&events),
            recorded: Arc::clone(&recorded),
            auto_release_after_first_write: true,
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "mid-stream RequestRelease should switch outputs seamlessly (err={:?})",
            player.last_error()
        );
        assert!(player.last_error().is_none());
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        assert_eq!(reset_yields.load(Ordering::SeqCst), 1);
        assert!(drop_flag.load(Ordering::SeqCst));
        assert!(reservation_released.load(Ordering::SeqCst));
        assert!(!player.output_is_bit_perfect());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &["open_hw", "drop_hw", "release_reservation", "open_fallback"]
        );
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 24_000 * 2);
        for (i, &v) in rec.iter().enumerate() {
            assert_eq!(v, expected_i32(i), "sample {i}");
        }
        player.shutdown();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn request_release_while_paused_releases_immediately_and_reopens_on_resume() {
        let path = write_temp_wav(48_000, "rel_paused");
        let opens = Arc::new(AtomicU64::new(0));
        let reset_yields = Arc::new(AtomicU64::new(0));
        let release_flag = Arc::new(AtomicBool::new(false));
        let drop_flag = Arc::new(AtomicBool::new(false));
        let first_write_flag = Arc::new(AtomicBool::new(false));
        let reservation_released = Arc::new(AtomicBool::new(false));
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = ReleasableFactory {
            opens: Arc::clone(&opens),
            reset_yields: Arc::clone(&reset_yields),
            release_flag: Arc::clone(&release_flag),
            drop_flag: Arc::clone(&drop_flag),
            first_write_flag: Arc::clone(&first_write_flag),
            reservation_released: Arc::clone(&reservation_released),
            events: Arc::clone(&events),
            recorded: Arc::clone(&recorded),
            auto_release_after_first_write: false,
        };
        let player = Player::with_factory(
            Box::new(factory),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play(&path);
        assert!(wait_flag(&first_write_flag, Duration::from_secs(5)));
        player.pause();
        assert!(player.wait_for_state(PlayerState::Paused, Duration::from_secs(5)));

        // Trigger RequestRelease while paused: output and reservation must
        // drop immediately without waiting for Resume.
        release_flag.store(true, Ordering::SeqCst);
        assert!(
            wait_flag(&drop_flag, Duration::from_secs(2)),
            "paused output was not dropped on RequestRelease"
        );
        assert!(
            wait_flag(&reservation_released, Duration::from_secs(2)),
            "reservation was not released while paused"
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        // Resuming opens the fallback output and completes without error.
        player.resume();
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "resume after paused release failed (err={:?})",
            player.last_error()
        );
        assert!(player.last_error().is_none());
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        assert!(!player.output_is_bit_perfect());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &["open_hw", "drop_hw", "release_reservation", "open_fallback"]
        );
        assert_eq!(recorded.lock().unwrap().len(), 48_000 * 2);
        player.shutdown();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn skip_on_error_advances_past_bad_initial_tracks() {
        let missing = PathBuf::from("/nonexistent/muktosur-skip-0.wav");
        let corrupt = std::env::temp_dir().join(format!(
            "muktosur-test-{}-corrupt_init.wav",
            std::process::id()
        ));
        std::fs::write(&corrupt, b"not a valid audio container").unwrap();
        let good = write_temp_wav(16_000, "skip_init_good");

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_out = RecordingOutput {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        let player = test_player(Box::new(rec_out));
        player.play_queue(vec![missing, corrupt.clone(), good.clone()]);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "should skip bad initial tracks and finish good track (state={:?}, err={:?})",
            player.state(),
            player.last_error()
        );
        assert!(player.last_error().is_none());
        assert_eq!(player.current_index(), Some(2));
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 16_000 * 2);
        for (i, &v) in rec.iter().enumerate() {
            assert_eq!(v, expected_i32(i), "sample {i}");
        }
        player.shutdown();
        std::fs::remove_file(&corrupt).ok();
        std::fs::remove_file(&good).ok();
    }

    #[test]
    fn skip_on_error_advances_gaplessly_past_bad_middle_track() {
        let t0 = write_temp_wav(16_000, "skip_mid_0");
        let bad1 = PathBuf::from("/nonexistent/muktosur-skip-mid-1.wav");
        let t2 = write_temp_wav(16_000, "skip_mid_2");

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_out = RecordingOutput {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        let player = test_player(Box::new(rec_out));
        player.play_queue(vec![t0.clone(), bad1, t2.clone()]);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "should skip missing middle track gaplessly (state={:?}, err={:?})",
            player.state(),
            player.last_error()
        );
        assert!(player.last_error().is_none());
        assert_eq!(player.current_index(), Some(2));
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 32_000 * 2);
        for (i, &v) in rec.iter().enumerate() {
            let local = i % (16_000 * 2);
            assert_eq!(v, expected_i32(local), "sample {i}");
        }
        player.shutdown();
        std::fs::remove_file(&t0).ok();
        std::fs::remove_file(&t2).ok();
    }

    #[test]
    fn skip_on_error_next_advances_past_bad_track() {
        let t0 = write_temp_wav(48_000, "skip_next_0");
        let bad1 = PathBuf::from("/nonexistent/muktosur-skip-next-1.wav");
        let t2 = write_temp_wav(16_000, "skip_next_2");

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_out = RecordingOutput {
            recorded: Arc::clone(&recorded),
            written_frames: Arc::new(AtomicU64::new(0)),
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
        };
        let player = test_player(Box::new(rec_out));
        player.play_queue(vec![t0.clone(), bad1, t2.clone()]);
        // Wait until track 0 is actively playing before skipping via next().
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while recorded.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        player.next();
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "next() onto broken track should skip to playable track (state={:?}, err={:?})",
            player.state(),
            player.last_error()
        );
        assert!(player.last_error().is_none());
        assert_eq!(player.current_index(), Some(2));
        player.shutdown();
        std::fs::remove_file(&t0).ok();
        std::fs::remove_file(&t2).ok();
    }

    #[test]
    fn skip_on_error_stops_with_error_when_all_tracks_fail() {
        let missing = PathBuf::from("/nonexistent/muktosur-skip-all-0.wav");
        let corrupt = std::env::temp_dir().join(format!(
            "muktosur-test-{}-corrupt_all.wav",
            std::process::id()
        ));
        std::fs::write(&corrupt, b"invalid wav data").unwrap();

        let player = test_player(Box::new(NullOutput::new(2)));
        player.play_queue(vec![missing, corrupt.clone()]);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while (player.last_error().is_none() || player.state() != PlayerState::Stopped)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(player.state(), PlayerState::Stopped);
        assert_eq!(player.current_index(), Some(1));
        assert!(player.last_error().is_some());
        player.shutdown();
        std::fs::remove_file(&corrupt).ok();
    }

    #[test]
    fn reopen_recovers_when_old_output_flush_fails() {
        // Unit test for OutputSink::reopen: when flushing buffered tail frames
        // to the old factory-backed output fails, reopen must drop the old
        // output and open the new track's output instead of returning false
        // with the error suppressed.
        struct AlwaysFailOutput;
        impl Output for AlwaysFailOutput {
            fn write_interleaved_i32(&mut self, _samples: &[i32]) -> Result<()> {
                Err("simulated old-output tail flush failure".into())
            }
            fn frames_written(&self) -> u64 {
                0
            }
            fn channels(&self) -> u16 {
                2
            }
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn bits_per_sample(&self) -> u16 {
                16
            }
        }
        struct OpenNewFactory {
            opens: Arc<AtomicU64>,
        }
        impl OutputFactory for OpenNewFactory {
            fn open(&mut self, info: StreamInfo) -> Result<Box<dyn Output>> {
                self.opens.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(RecordingOutput {
                    recorded: Arc::new(Mutex::new(Vec::new())),
                    written_frames: Arc::new(AtomicU64::new(0)),
                    channels: info.channels,
                    sample_rate: info.sample_rate,
                    bits_per_sample: info.bits_per_sample,
                }))
            }
        }

        let shared = Shared::new(false, 5, ReplayGainMode::Off, 0.0);
        let opens = Arc::new(AtomicU64::new(0));
        let mut sink = OutputSink {
            current: Some(Box::new(AlwaysFailOutput)),
            factory: Some(Box::new(OpenNewFactory {
                opens: Arc::clone(&opens),
            })),
            channels: 2,
            chunk_samples: CHUNK_FRAMES * 2,
            buffer: vec![1, 2, 3, 4],
            fade_frames: 0,
            fade_in: FadeIn {
                remaining: 0,
                total: 0,
            },
            reopen_failed: false,
        };
        let next_info = StreamInfo {
            sample_rate: 44_100,
            channels: 1,
            bits_per_sample: 24,
            replaygain_track_db: None,
            replaygain_album_db: None,
            replaygain_peak: None,
        };
        assert!(sink.reopen(next_info, &shared));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(shared.take_error().is_none());
        let cur = sink.current.as_ref().expect("new output opened");
        assert_eq!(cur.sample_rate(), 44_100);
        assert_eq!(cur.channels(), 1);
        assert!(sink.buffer.is_empty());
        assert!(!sink.reopen_failed);
    }

    #[test]
    fn seek_recovers_after_fade_out_write_error() {
        // When Seek triggers an epoch-flush fade-out write that fails,
        // output_thread must reopen using current_info_for_epoch instead of
        // stalling silently with sink.current == None.
        let t1 = write_temp_wav(48_000, "seek_fade_err");
        struct FailFadeWriteFactory {
            opens: Arc<AtomicU64>,
            fail_next: Arc<AtomicBool>,
            recorded: Arc<Mutex<Vec<i32>>>,
            written_frames: Arc<AtomicU64>,
        }
        struct ConditionalFailOutput {
            fail_next: Arc<AtomicBool>,
            recorded: Arc<Mutex<Vec<i32>>>,
            written_frames: Arc<AtomicU64>,
            channels: u16,
            sample_rate: u32,
            bits_per_sample: u16,
        }
        impl Output for ConditionalFailOutput {
            fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Err("simulated fade-out write failure".into());
                }
                self.recorded.lock().unwrap().extend_from_slice(samples);
                self.written_frames
                    .fetch_add((samples.len() / self.channels as usize) as u64, Ordering::SeqCst);
                Ok(())
            }
            fn frames_written(&self) -> u64 {
                self.written_frames.load(Ordering::SeqCst)
            }
            fn channels(&self) -> u16 {
                self.channels
            }
            fn sample_rate(&self) -> u32 {
                self.sample_rate
            }
            fn bits_per_sample(&self) -> u16 {
                self.bits_per_sample
            }
        }
        impl OutputFactory for FailFadeWriteFactory {
            fn open(&mut self, info: StreamInfo) -> Result<Box<dyn Output>> {
                self.opens.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(ConditionalFailOutput {
                    fail_next: Arc::clone(&self.fail_next),
                    recorded: Arc::clone(&self.recorded),
                    written_frames: Arc::clone(&self.written_frames),
                    channels: info.channels,
                    sample_rate: info.sample_rate,
                    bits_per_sample: info.bits_per_sample,
                }))
            }
        }

        let opens = Arc::new(AtomicU64::new(0));
        let fail_next = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let written_frames = Arc::new(AtomicU64::new(0));
        let player = Player::with_factory(
            Box::new(FailFadeWriteFactory {
                opens: Arc::clone(&opens),
                fail_next: Arc::clone(&fail_next),
                recorded: Arc::clone(&recorded),
                written_frames: Arc::clone(&written_frames),
            }),
            PlayerConfig {
                fades_enabled: true,
                fade_ms: 5,
                ..Default::default()
            },
        );
        player.play_queue(vec![t1.clone()]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while recorded.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        fail_next.store(true, Ordering::SeqCst);
        player.seek(24_000);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "must reopen after Seek fade-out error (state={:?}, err={:?}, opens={})",
            player.state(),
            player.last_error(),
            opens.load(Ordering::SeqCst)
        );
        assert!(player.last_error().is_none());
        assert!(opens.load(Ordering::SeqCst) >= 2);
        player.shutdown();
        std::fs::remove_file(&t1).ok();
    }

    #[test]
    fn push_to_ring_clears_guard_and_aborts_on_epoch_bump() {
        let shared = Shared::new(false, 5, ReplayGainMode::Off, 0.0);
        let (mut prod, mut cons) = rtrb::RingBuffer::new(4);
        assert!(push_to_ring(&mut prod, &[1, 2], &shared, 0));
        assert!(!shared.producer_in_push.load(Ordering::SeqCst));
        assert_eq!(cons.pop().unwrap(), 1);
        assert_eq!(cons.pop().unwrap(), 2);

        shared.bump_epoch();
        assert!(!push_to_ring(&mut prod, &[3, 4], &shared, 0));
        assert!(!shared.producer_in_push.load(Ordering::SeqCst));
        assert!(cons.pop().is_err());
    }

    #[test]
    fn repeat_all_stops_when_all_tracks_fail() {
        let bad0 = PathBuf::from("/nonexistent/muktosur-repeat-all-fail-0.wav");
        let bad1 = PathBuf::from("/nonexistent/muktosur-repeat-all-fail-1.wav");
        let player = test_player(Box::new(NullOutput::new(2)));
        player.set_repeat(RepeatMode::All);
        player.play_queue(vec![bad0, bad1]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while (player.last_error().is_none() || player.state() != PlayerState::Stopped)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(player.state(), PlayerState::Stopped);
        assert!(player.last_error().is_some());
        player.shutdown();
    }

    #[test]
    fn apply_dsp_to_tail_attenuates_fade_tail() {
        let mut dsp = DspState {
            vol_db_current: -20.0,
            rg_current: 1.0,
            rng_state: 1,
            scratch_f64: Vec::new(),
            scratch_dsp: Vec::new(),
            eq_state: None,
            cf_state: None,
            eq_seen_gen: 0,
            eq_seen_rate: 48_000,
            eq_seen_channels: 2,
        };
        let mut tail = vec![1_000_000_000i32; 64];
        apply_dsp_to_tail(&mut tail, 2, 32, &mut dsp);
        let max_abs = tail.iter().map(|v| (*v as i64).abs()).max().unwrap_or(0);
        // -20 dB = 0.1× -> ~100M (not raw 1B full-scale).
        assert!(max_abs < 150_000_000, "expected attenuated tail, got {max_abs}");
        assert!(max_abs > 50_000_000, "expected non-silent tail, got {max_abs}");
    }
}
