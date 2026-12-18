//! Native PipeWire audio output (`pw_stream` over `MainLoopRc`).
//!
//! Connects directly to PipeWire without going through `pipewire-pulse`
//! and sets `node.rate = "1/<rate>"` so PipeWire can adapt the sink
//! clock rate when supported. PipeWire remains a graph mixer/resampler
//! server when needed, so [`Output::is_bit_perfect`] stays `false`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use muktosur_core::{pack_i32, SampleFormat, StreamInfo};
use pipewire as pw;
use pw::context::ContextRc;
use pw::loop_::Timeout;
use pw::main_loop::MainLoopRc;
use pw::properties::properties;
use pw::spa;
use pw::stream::{StreamFlags, StreamRc, StreamState};
use spa::param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS};
use spa::pod::serialize::PodSerializer;
use spa::pod::{Object, Pod, Value};

use crate::output::{Output, Result};

static PW_INIT: Once = Once::new();

fn boxed(e: impl std::fmt::Display) -> Box<dyn std::error::Error + Send + Sync> {
    e.to_string().into()
}

fn core_format_for(bits: u16) -> (SampleFormat, u16, AudioFormat) {
    match bits {
        0 => (SampleFormat::S32Le, 32, AudioFormat::S32LE),
        1..=16 => (SampleFormat::S16Le, 16, AudioFormat::S16LE),
        17..=24 => (SampleFormat::S24Le, 24, AudioFormat::S24_32LE),
        _ => (SampleFormat::S32Le, 32, AudioFormat::S32LE),
    }
}

fn default_channel_positions(channels: u16) -> Option<[u32; MAX_CHANNELS]> {
    let mut pos = [0u32; MAX_CHANNELS];
    match channels {
        1 => {
            pos[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
            Some(pos)
        }
        2 => {
            pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
            Some(pos)
        }
        6 => {
            pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
            pos[2] = spa::sys::SPA_AUDIO_CHANNEL_FC;
            pos[3] = spa::sys::SPA_AUDIO_CHANNEL_LFE;
            pos[4] = spa::sys::SPA_AUDIO_CHANNEL_RL;
            pos[5] = spa::sys::SPA_AUDIO_CHANNEL_RR;
            Some(pos)
        }
        8 => {
            pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
            pos[2] = spa::sys::SPA_AUDIO_CHANNEL_FC;
            pos[3] = spa::sys::SPA_AUDIO_CHANNEL_LFE;
            pos[4] = spa::sys::SPA_AUDIO_CHANNEL_RL;
            pos[5] = spa::sys::SPA_AUDIO_CHANNEL_RR;
            pos[6] = spa::sys::SPA_AUDIO_CHANNEL_SL;
            pos[7] = spa::sys::SPA_AUDIO_CHANNEL_SR;
            Some(pos)
        }
        _ => None,
    }
}

enum PwCmd {
    Drain,
    Quit,
}

pub struct PipeWireOutput {
    producer: rtrb::Producer<u8>,
    cmd_tx: Option<pw::channel::Sender<PwCmd>>,
    handle: Option<std::thread::JoinHandle<()>>,
    channels: u16,
    sample_rate: u32,
    bits: u16,
    format: SampleFormat,
    stride: usize,
    frames: AtomicU64,
    consumed: Arc<AtomicU64>,
    scratch: Vec<u8>,
    stream_dead: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl PipeWireOutput {
    pub fn open(info: StreamInfo) -> Result<Self> {
        Self::open_target(None, info)
    }

    pub fn open_target(target: Option<&str>, info: StreamInfo) -> Result<Self> {
        PW_INIT.call_once(pw::init);
        let channels = info.channels.max(1);
        // No channel-position mapping for exotic layouts (3-5, 7, >8 ch):
        // fail here so the factory falls back to Pulse instead of sending
        // zeroed positions the server may reject or mis-route.
        if default_channel_positions(channels).is_none() {
            return Err(boxed(format!(
                "PipeWire output: unsupported channel layout ({channels} ch)"
            )));
        }
        let rate = info.sample_rate.max(8_000);
        let (format, bits, pw_fmt) = core_format_for(info.bits_per_sample);
        let stride = channels as usize * format.bytes_per_sample();
        // ~250 ms ring cushion, exact frame-size multiple so the consumer
        // only ever reads whole frames.
        let ring_frames = (rate as usize / 4).max(4096);
        let (producer, consumer) = rtrb::RingBuffer::<u8>::new(ring_frames * stride);
        let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCmd>();
        let (ready_tx, ready_rx) =
            std::sync::mpsc::sync_channel::<std::result::Result<(), String>>(1);
        let stream_dead = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        let consumed = Arc::new(AtomicU64::new(0));
        let consumed_worker = Arc::clone(&consumed);
        let dead_worker = Arc::clone(&stream_dead);
        let err_worker = Arc::clone(&last_error);
        let target_owned = target.filter(|s| !s.is_empty()).map(str::to_string);

        let handle = std::thread::Builder::new()
            .name("muktosur-pipewire".to_string())
            .spawn(move || {
                pw_thread(
                    consumer,
                    cmd_rx,
                    rate,
                    channels,
                    stride,
                    pw_fmt,
                    target_owned,
                    ready_tx,
                    dead_worker,
                    err_worker,
                    consumed_worker,
                );
            })
            .map_err(|e| boxed(format!("spawn pipewire thread: {e}")))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                producer,
                cmd_tx: Some(cmd_tx),
                handle: Some(handle),
                channels,
                sample_rate: rate,
                bits,
                format,
                stride,
                frames: AtomicU64::new(0),
                consumed,
                scratch: Vec::new(),
                stream_dead,
                last_error,
            }),
            Ok(Err(e)) => {
                let _ = cmd_tx.send(PwCmd::Quit);
                stream_dead.store(true, Ordering::Release);
                drop(handle); // detach: never block unbounded on a wedged worker
                Err(boxed(e))
            }
            Err(_) => {
                // The 3 s timeout must not be defeated by joining a thread
                // stuck before it ever attaches the command channel (the
                // buffered Quit would never be consumed). Detach instead:
                // dropping `cmd_tx` closes the channel and the worker exits
                // once it reaches its loop.
                let _ = cmd_tx.send(PwCmd::Quit);
                stream_dead.store(true, Ordering::Release);
                drop(handle);
                Err(boxed("timed out connecting to PipeWire daemon"))
            }
        }
    }

    /// Frames actually copied out of the ring by the process callback.
    pub fn frames_consumed(&self) -> u64 {
        self.consumed.load(Ordering::SeqCst)
    }

    fn worker_error(&self, fallback: &str) -> String {
        self.last_error
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| fallback.to_string())
    }
}

impl Output for PipeWireOutput {
    fn write_interleaved_i32(&mut self, samples: &[i32]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        let needed = samples.len() * self.format.bytes_per_sample();
        self.scratch.resize(needed, 0);
        let packed = pack_i32(samples, self.format, &mut self.scratch);
        if packed == 0 || !packed.is_multiple_of(self.stride) {
            return Err(boxed("PipeWire write must be a non-empty multiple of frame size"));
        }
        debug_assert_eq!(packed, needed);

        let mut offset = 0usize;
        let deadline = Instant::now() + Duration::from_secs(5);
        // On error exits, credit the frames already pushed to the ring so
        // the engine retries only the unwritten tail after a reopen.
        macro_rules! partial {
            () => {
                self.frames
                    .fetch_add((offset / self.stride) as u64, Ordering::SeqCst)
            };
        }
        while offset < packed {
            if self.stream_dead.load(Ordering::Acquire) {
                partial!();
                return Err(boxed(self.worker_error("PipeWire stream disconnected")));
            }
            // Write only whole frames so the ring consumer stays frame-aligned.
            let avail_bytes = self.producer.slots().min(packed - offset);
            let whole = avail_bytes / self.stride * self.stride;
            if whole > 0 {
                if let Ok(mut chunk) = self.producer.write_chunk(whole) {
                    let (a, b) = chunk.as_mut_slices();
                    let first = a.len();
                    a.copy_from_slice(&self.scratch[offset..offset + first]);
                    b.copy_from_slice(&self.scratch[offset + first..offset + whole]);
                    chunk.commit_all();
                    offset += whole;
                    continue;
                }
            }
            if Instant::now() >= deadline {
                partial!();
                return Err(boxed("timed out waiting for PipeWire ring space"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }

        let ch = self.channels.max(1) as usize;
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
        // Keep the engine resampler disengaged; PipeWire adapts or resamples.
        self.sample_rate
    }

    fn bits_per_sample(&self) -> u16 {
        self.bits
    }

    fn backend_name(&self) -> &'static str {
        "PipeWire"
    }
}

impl Drop for PipeWireOutput {
    fn drop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let cmd = if self.stream_dead.load(Ordering::Acquire) {
                PwCmd::Quit
            } else {
                PwCmd::Drain
            };
            let _ = tx.send(cmd);
        }
        if let Some(handle) = self.handle.take() {
            // Detach rather than join unboundedly: Drop must never hang
            // engine shutdown behind a wedged PipeWire worker. The worker
            // owns its ring consumer and exits on Quit/channel-close.
            drop(handle);
        }
    }
}

struct StreamUserData {
    consumer: rtrb::Consumer<u8>,
    stride: usize,
    draining: bool,
    flushed: bool,
    started_audio: bool,
    ever_ready: bool,
    is_streaming: bool,
    should_quit: bool,
    drain_deadline: Option<Instant>,
    ready_tx: Option<std::sync::mpsc::SyncSender<std::result::Result<(), String>>>,
    stream_dead: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    consumed: Arc<AtomicU64>,
}

fn record_error(slot: &Arc<Mutex<Option<String>>>, dead: &Arc<AtomicBool>, msg: String) {
    if let Ok(mut g) = slot.lock() {
        if g.is_none() {
            *g = Some(msg);
        }
    }
    dead.store(true, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
fn pw_thread(
    consumer: rtrb::Consumer<u8>,
    cmd_rx: pw::channel::Receiver<PwCmd>,
    rate: u32,
    channels: u16,
    stride: usize,
    pw_fmt: AudioFormat,
    target: Option<String>,
    ready_tx: std::sync::mpsc::SyncSender<std::result::Result<(), String>>,
    stream_dead: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    consumed: Arc<AtomicU64>,
) {
    let mainloop = match MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => {
            let msg = format!("PipeWire MainLoop init failed: {e}");
            record_error(&last_error, &stream_dead, msg.clone());
            let _ = ready_tx.send(Err(msg));
            return;
        }
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("PipeWire Context init failed: {e}");
            record_error(&last_error, &stream_dead, msg.clone());
            let _ = ready_tx.send(Err(msg));
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("PipeWire connect failed: {e}");
            record_error(&last_error, &stream_dead, msg.clone());
            let _ = ready_tx.send(Err(msg));
            return;
        }
    };

    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::APP_NAME => "Muktosur",
        *pw::keys::NODE_NAME => "muktosur",
        *pw::keys::NODE_DESCRIPTION => "Muktosur",
        "node.rate" => format!("1/{rate}"),
    };
    if let Some(t) = target {
        props.insert("target.object", t);
    }

    let stream = match StreamRc::new(core.clone(), "muktosur", props) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("PipeWire stream create failed: {e}");
            record_error(&last_error, &stream_dead, msg.clone());
            let _ = ready_tx.send(Err(msg));
            return;
        }
    };

    let state_slot = Rc::new(RefCell::new(StreamUserData {
        consumer,
        stride,
        draining: false,
        flushed: false,
        started_audio: false,
        ever_ready: false,
        is_streaming: false,
        should_quit: false,
        drain_deadline: None,
        ready_tx: Some(ready_tx),
        stream_dead: Arc::clone(&stream_dead),
        last_error: Arc::clone(&last_error),
        consumed,
    }));

    let _core_listener = core
        .add_listener_local()
        .error({
            let st = Rc::clone(&state_slot);
            move |id, _seq, _res, message| {
                if id == pw::core::PW_ID_CORE {
                    let msg = format!("PipeWire core error: {message}");
                    let mut ud = st.borrow_mut();
                    record_error(&ud.last_error, &ud.stream_dead, msg.clone());
                    if let Some(tx) = ud.ready_tx.take() {
                        let _ = tx.send(Err(msg));
                    }
                    ud.should_quit = true;
                }
            }
        })
        .register();

    let _stream_listener = stream
        .add_local_listener_with_user_data(())
        .state_changed({
            let st = Rc::clone(&state_slot);
            move |_stream, _, _old, new| {
                let mut ud = st.borrow_mut();
                match new {
                    StreamState::Paused => {
                        ud.is_streaming = false;
                        ud.ever_ready = true;
                        if let Some(tx) = ud.ready_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    StreamState::Streaming => {
                        ud.is_streaming = true;
                        ud.ever_ready = true;
                        if let Some(tx) = ud.ready_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    StreamState::Error(msg) => {
                        ud.is_streaming = false;
                        let err = format!("PipeWire stream error: {msg}");
                        record_error(&ud.last_error, &ud.stream_dead, err.clone());
                        if let Some(tx) = ud.ready_tx.take() {
                            let _ = tx.send(Err(err));
                        }
                        ud.should_quit = true;
                    }
                    StreamState::Unconnected => {
                        ud.is_streaming = false;
                        if ud.ever_ready && !ud.draining {
                            record_error(
                                &ud.last_error,
                                &ud.stream_dead,
                                "PipeWire stream disconnected".to_string(),
                            );
                            ud.should_quit = true;
                        }
                    }
                    StreamState::Connecting => {
                        ud.is_streaming = false;
                    }
                }
            }
        })
        .drained({
            let st = Rc::clone(&state_slot);
            move |_stream, _| {
                st.borrow_mut().should_quit = true;
            }
        })
        .process({
            let st = Rc::clone(&state_slot);
            move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                #[cfg(feature = "pipewire-0_3_49")]
                let requested = buffer.requested() as usize;
                #[cfg(not(feature = "pipewire-0_3_49"))]
                let requested = 0usize;
                let mut ud = st.borrow_mut();
                let stride = ud.stride;
                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }
                let data = &mut datas[0];
                let max_frames = data.data().map(|s| s.len() / stride).unwrap_or(0);
                if max_frames == 0 {
                    return;
                }
                let target_frames = if requested > 0 {
                    requested.min(max_frames)
                } else {
                    max_frames
                };
                let avail_frames = ud.consumer.slots() / stride;
                let copy_frames = avail_frames.min(target_frames);

                let (chunk_size, should_flush) = if copy_frames > 0 {
                    ud.started_audio = true;
                    let copy_bytes = copy_frames * stride;
                    if let (Some(slice), Ok(chunk)) =
                        (data.data(), ud.consumer.read_chunk(copy_bytes))
                    {
                        let (a, b) = chunk.as_slices();
                        let first = a.len();
                        slice[..first].copy_from_slice(a);
                        slice[first..copy_bytes].copy_from_slice(b);
                        chunk.commit_all();
                        ud.consumed.fetch_add(copy_frames as u64, Ordering::Relaxed);
                        (copy_bytes, false)
                    } else {
                        (0, false)
                    }
                } else if ud.draining {
                    (0, true)
                } else {
                    // Keep the PipeWire stream fed cleanly on startup / brief
                    // ring gaps without advancing frame counters.
                    let silence = target_frames * stride;
                    if let Some(slice) = data.data() {
                        slice[..silence].fill(0);
                    }
                    (silence, false)
                };

                {
                    let chunk = data.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = stride as _;
                    *chunk.size_mut() = chunk_size as _;
                }
                drop(buffer);

                let mut flush_now = false;
                if should_flush && !ud.flushed {
                    ud.flushed = true;
                    if !ud.started_audio {
                        ud.should_quit = true;
                    } else {
                        flush_now = true;
                    }
                }
                drop(ud);

                if flush_now && stream.flush(true).is_err() {
                    st.borrow_mut().should_quit = true;
                }
            }
        })
        .register();

    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(pw_fmt);
    audio_info.set_rate(rate);
    audio_info.set_channels(channels as u32);
    if let Some(pos) = default_channel_positions(channels) {
        audio_info.set_position(pos);
    }

    let values: Vec<u8> = match PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: audio_info.into(),
        }),
    ) {
        Ok((cursor, _)) => cursor.into_inner(),
        Err(e) => {
            let msg = format!("PipeWire format serialize failed: {e:?}");
            record_error(&last_error, &stream_dead, msg.clone());
            if let Some(tx) = state_slot.borrow_mut().ready_tx.take() {
                let _ = tx.send(Err(msg));
            }
            return;
        }
    };

    let Some(pod) = Pod::from_bytes(&values) else {
        let msg = "PipeWire format pod invalid".to_string();
        record_error(&last_error, &stream_dead, msg.clone());
        if let Some(tx) = state_slot.borrow_mut().ready_tx.take() {
            let _ = tx.send(Err(msg));
        }
        return;
    };

    let mut params = [pod];
    if let Err(e) = stream.connect(
        spa::utils::Direction::Output,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let msg = format!("PipeWire stream connect failed: {e}");
        record_error(&last_error, &stream_dead, msg.clone());
        if let Some(tx) = state_slot.borrow_mut().ready_tx.take() {
            let _ = tx.send(Err(msg));
        }
        return;
    }

    let _cmd_receiver = cmd_rx.attach(mainloop.loop_(), {
        let st = Rc::clone(&state_slot);
        let stream_c = stream.clone();
        move |cmd| match cmd {
            PwCmd::Quit => st.borrow_mut().should_quit = true,
            PwCmd::Drain => {
                let mut ud = st.borrow_mut();
                ud.draining = true;
                // Queued-but-not-yet-processed audio must drain even if the
                // stream has not started consuming yet (short/paused tails);
                // only quit immediately when the ring is actually empty.
                let has_audio = ud.consumer.slots() >= ud.stride;
                let quit_now = !has_audio && (!ud.is_streaming || !ud.started_audio);
                let flush_now = !quit_now && ud.consumer.slots() < ud.stride && !ud.flushed;
                if flush_now {
                    ud.flushed = true;
                }
                if quit_now {
                    ud.should_quit = true;
                } else {
                    // Ring holds ~250 ms of audio; allow startup + drain.
                    let grace = if has_audio { 3_000 } else { 750 };
                    ud.drain_deadline = Some(Instant::now() + Duration::from_millis(grace));
                }
                let dead = Arc::clone(&ud.stream_dead);
                let err_slot = Arc::clone(&ud.last_error);
                drop(ud);

                if flush_now && stream_c.flush(true).is_err() {
                    record_error(&err_slot, &dead, "PipeWire flush failed".to_string());
                    st.borrow_mut().should_quit = true;
                }
            }
        }
    });

    while !state_slot.borrow().should_quit {
        let timeout = match state_slot.borrow().drain_deadline {
            Some(deadline) => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                Timeout::Finite(rem.max(Duration::from_millis(1)))
            }
            None => Timeout::Infinite,
        };
        mainloop.loop_().iterate(timeout);
    }
    // Any thread exit is terminal for writers: fail fast instead of letting
    // the producer spin until its ring timeout.
    stream_dead.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_bit_depths_to_spa_audio_formats() {
        assert_eq!(
            core_format_for(16),
            (SampleFormat::S16Le, 16, AudioFormat::S16LE)
        );
        assert_eq!(
            core_format_for(24),
            (SampleFormat::S24Le, 24, AudioFormat::S24_32LE)
        );
        assert_eq!(
            core_format_for(32),
            (SampleFormat::S32Le, 32, AudioFormat::S32LE)
        );
        assert_eq!(
            core_format_for(0),
            (SampleFormat::S32Le, 32, AudioFormat::S32LE)
        );
    }

    #[test]
    fn channel_positions_cover_common_layouts() {
        let mono = default_channel_positions(1).unwrap();
        assert_eq!(mono[0], spa::sys::SPA_AUDIO_CHANNEL_MONO);
        let stereo = default_channel_positions(2).unwrap();
        assert_eq!(stereo[0], spa::sys::SPA_AUDIO_CHANNEL_FL);
        assert_eq!(stereo[1], spa::sys::SPA_AUDIO_CHANNEL_FR);
        assert!(default_channel_positions(6).is_some());
        assert!(default_channel_positions(8).is_some());
        assert!(default_channel_positions(5).is_none());
    }

    #[test]
    #[ignore = "needs running PipeWire daemon"]
    fn pipewire_plays_silent_stream_cleanly() {
        let info = StreamInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            replaygain_track_db: None,
            replaygain_album_db: None,
            replaygain_peak: None,
        };
        let mut out = PipeWireOutput::open(info).expect("open PipeWire output");
        assert_eq!(out.backend_name(), "PipeWire");
        assert!(!out.is_bit_perfect());
        let silence = vec![0i32; 1024 * 2];
        for _ in 0..10 {
            out.write_interleaved_i32(&silence)
                .expect("write to PipeWire");
        }
        assert_eq!(out.frames_written(), 10_240);
        // Frames must actually be consumed by the server (realtime), not
        // just queued in the ring: 10240 frames @48k = ~213 ms of audio.
        let deadline = Instant::now() + Duration::from_secs(5);
        while out.frames_consumed() < 10_240 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            out.frames_consumed(),
            10_240,
            "PipeWire server did not consume the written frames"
        );
    }

    #[test]
    #[ignore = "needs running PipeWire daemon"]
    fn player_plays_gapless_wavs_via_pipewire_factory() {
        use crate::engine::{Player, PlayerConfig, PlayerState};
        use crate::output::DualOutputFactory;
        let wav = {
            let frames = 9_600usize;
            let data = vec![0u8; frames * 4];
            let mut out = Vec::new();
            out.extend_from_slice(b"RIFF");
            out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
            out.extend_from_slice(b"WAVEfmt ");
            out.extend_from_slice(&16u32.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&2u16.to_le_bytes());
            out.extend_from_slice(&48_000u32.to_le_bytes());
            out.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
            out.extend_from_slice(&4u16.to_le_bytes());
            out.extend_from_slice(&16u16.to_le_bytes());
            out.extend_from_slice(b"data");
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&data);
            out
        };
        let t1 = std::env::temp_dir().join(format!("muktosur-pw-t1-{}.wav", std::process::id()));
        let t2 = std::env::temp_dir().join(format!("muktosur-pw-t2-{}.wav", std::process::id()));
        std::fs::write(&t1, &wav).unwrap();
        std::fs::write(&t2, &wav).unwrap();

        let player = Player::with_factory(
            Box::new(DualOutputFactory::new("pipewire", false)),
            PlayerConfig {
                fades_enabled: false,
                ..Default::default()
            },
        );
        player.play_queue(vec![t1.clone(), t2.clone()]);
        assert!(
            player.wait_for_state(PlayerState::Ended, Duration::from_secs(10)),
            "PipeWire playback failed (err={:?})",
            player.last_error()
        );
        assert!(player.last_error().is_none());
        assert_eq!(player.output_backend(), Some("PipeWire"));
        assert!(!player.output_is_bit_perfect());
        assert_eq!(player.current_index(), Some(1));
        player.shutdown();
        std::fs::remove_file(&t1).ok();
        std::fs::remove_file(&t2).ok();
    }
}
