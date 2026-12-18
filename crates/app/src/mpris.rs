//! MPRIS D-Bus integration (media keys, desktop widgets).
//!
//! The mpris-server `Player` is `!Send` (Rc-based local server), so it
//! lives entirely on its own tokio current-thread runtime thread.
//! Callbacks drive the engine through a `Weak<Player>`; the GTK thread
//! pushes state changes back through a tokio mpsc command channel.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use mpris_server::{LoopStatus, Metadata, PlaybackStatus, Player as MprisPlayer, Time, TrackId};
use muktosur_audio::engine::{Player, PlayerState, RepeatMode};

#[derive(Default)]
struct TrackBounds {
    track_id: Option<String>,
    cue_start: u64,
    length_micros: i64, // -1 = unknown
}

enum MprisCommand {
    SetStatus(PlaybackStatus),
    SetMetadata {
        title: String,
        artist: String,
        album: String,
        duration_frames: u64,
        sample_rate: u32,
        path: String,
        cue_start: u64,
    },
    Seeked {
        position_frames: u64,
        sample_rate: u32,
    },
    SetPosition {
        position_frames: u64,
        sample_rate: u32,
    },
    SetVolume(f64),
    SetLoopStatus(LoopStatus),
    SetShuffle(bool),
}

pub struct MprisHandle {
    tx: Option<tokio::sync::mpsc::UnboundedSender<MprisCommand>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MprisHandle {
    fn drop(&mut self) {
        // Dropping `tx` exits the command loop, shutting down the LocalSet cleanly.
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn path_to_file_uri(path: &str) -> String {
    let mut out = String::from("file://");
    for &b in path.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn play(p: &Player) {
    match p.state() {
        PlayerState::Playing | PlayerState::Seeking => {}
        PlayerState::Paused => p.resume(),
        PlayerState::Stopped | PlayerState::Ended => p.restart(),
    }
}

fn repeat_to_loop(mode: RepeatMode) -> LoopStatus {
    match mode {
        RepeatMode::Off => LoopStatus::None,
        RepeatMode::All => LoopStatus::Playlist,
        RepeatMode::One => LoopStatus::Track,
    }
}

fn loop_to_repeat(status: LoopStatus) -> RepeatMode {
    match status {
        LoopStatus::None => RepeatMode::Off,
        LoopStatus::Playlist => RepeatMode::All,
        LoopStatus::Track => RepeatMode::One,
    }
}

fn toggle_play(p: &Player) {
    match p.state() {
        PlayerState::Playing | PlayerState::Seeking => p.pause(),
        PlayerState::Paused => p.resume(),
        PlayerState::Stopped | PlayerState::Ended => p.restart(),
    }
}

fn frames_to_micros(frames: u64, sample_rate: u32) -> i64 {
    if sample_rate == 0 {
        return 0;
    }
    let micros = (i128::from(frames) * 1_000_000) / i128::from(sample_rate);
    micros.clamp(0, i128::from(i64::MAX)) as i64
}

fn micros_to_frames(micros: i64, sample_rate: u32) -> i64 {
    if sample_rate == 0 {
        return 0;
    }
    let frames = (i128::from(micros) * i128::from(sample_rate)) / 1_000_000;
    frames.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn with_engine(slot: &Arc<Mutex<Weak<Player>>>, f: impl FnOnce(&Player)) {
    if let Some(p) = slot.lock().ok().and_then(|g| g.upgrade()) {
        f(&p);
    }
}

impl MprisHandle {
    pub fn spawn(engine: Arc<Mutex<Weak<Player>>>, initial_volume: f64) -> Option<Self> {
        let bounds = Arc::new(Mutex::new(TrackBounds {
            track_id: None,
            cue_start: 0,
            length_micros: -1,
        }));
        let bounds_thread = Arc::clone(&bounds);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let init_vol = if initial_volume.is_finite() {
            initial_volume.max(0.0)
        } else {
            1.0
        };
        let handle = std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            runtime.block_on(async move {
                let mpris_name = std::env::var("MUKTOSUR_MPRIS_NAME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Muktosur".to_string());
                let player = match MprisPlayer::builder(&mpris_name)
                    .identity("Muktosur")
                    .desktop_entry("io.github.muktosur.Muktosur")
                    .can_play(true)
                    .can_pause(true)
                    .can_seek(true)
                    .can_go_next(true)
                    .can_go_previous(true)
                    .can_quit(true)
                    .playback_status(PlaybackStatus::Stopped)
                    .loop_status(LoopStatus::None)
                    .shuffle(false)
                    .volume(init_vol)
                    .build()
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("muktosur: MPRIS init failed ({e}); continuing without MPRIS");
                        return;
                    }
                };
                eprintln!("muktosur: MPRIS player ready as org.mpris.MediaPlayer2.{mpris_name}");

                let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<MprisCommand>();
                if ready_tx.send(cmd_tx.clone()).is_err() {
                    return;
                }

                {
                    let w = engine.clone();
                    player.connect_play(move |_| {
                        with_engine(&w, play);
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_pause(move |_| {
                        with_engine(&w, |p| p.pause());
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_play_pause(move |_| {
                        with_engine(&w, toggle_play);
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_stop(move |_| {
                        with_engine(&w, |p| p.stop());
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_next(move |_| {
                        with_engine(&w, |p| p.next());
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_previous(move |_| {
                        with_engine(&w, |p| p.prev());
                    });
                }
                {
                    let w = engine.clone();
                    let b = Arc::clone(&bounds_thread);
                    let tx_seek = cmd_tx.clone();
                    player.connect_seek(move |_, offset: Time| {
                        let (min_frame, len) = b
                            .lock()
                            .map(|g| (g.cue_start, g.length_micros))
                            .unwrap_or((0, -1));
                        with_engine(&w, |p| {
                            if p.state() == PlayerState::Stopped {
                                return;
                            }
                            let rate = p.current_info().map(|i| i.sample_rate).unwrap_or(48_000);
                            let min_i = i64::try_from(min_frame).unwrap_or(i64::MAX);
                            let cur = i64::try_from(p.position_frames()).unwrap_or(i64::MAX);
                            let delta = micros_to_frames(offset.as_micros(), rate);
                            let mut target = cur.saturating_add(delta).max(min_i);
                            if len >= 0 {
                                let max_frame =
                                    min_i.saturating_add(micros_to_frames(len, rate));
                                target = target.min(max_frame);
                            }
                            let target_u64 = target.max(0) as u64;
                            p.seek(target_u64);
                            let rel_frames = target_u64.saturating_sub(min_frame);
                            let _ = tx_seek.send(MprisCommand::Seeked {
                                position_frames: rel_frames,
                                sample_rate: rate,
                            });
                        });
                    });
                }
                {
                    let w = engine.clone();
                    let b = Arc::clone(&bounds_thread);
                    let tx_seek = cmd_tx.clone();
                    player.connect_set_position(move |_, track_id, pos: Time| {
                        // Spec: ignore positions addressed to a stale track or out of range.
                        let (current_tid, base, len) = b
                            .lock()
                            .map(|g| (g.track_id.clone(), g.cue_start, g.length_micros))
                            .unwrap_or((None, 0, -1));
                        if current_tid.as_deref() != Some(track_id.as_str()) {
                            return;
                        }
                        let micros = pos.as_micros();
                        if micros < 0 || (len >= 0 && micros > len) {
                            return;
                        }
                        with_engine(&w, |p| {
                            let rate = p.current_info().map(|i| i.sample_rate).unwrap_or(48_000);
                            let rel_frames = micros_to_frames(micros, rate).max(0) as u64;
                            p.seek(base.saturating_add(rel_frames));
                            let _ = tx_seek.send(MprisCommand::Seeked {
                                position_frames: rel_frames,
                                sample_rate: rate,
                            });
                        });
                    });
                }
                {
                    let w = engine.clone();
                    let tx_vol = cmd_tx.clone();
                    player.connect_set_volume(move |_, volume: f64| {
                        if !volume.is_finite() {
                            return;
                        }
                        let db = if volume > 0.0 {
                            (20.0 * volume.log10()).clamp(-40.0, 12.0)
                        } else {
                            -40.0
                        };
                        let lin = if db <= -39.9 {
                            0.0
                        } else {
                            muktosur_core::dsp::db_to_gain(db)
                        };
                        with_engine(&w, |p| {
                            p.set_volume_db(db);
                        });
                        let _ = tx_vol.send(MprisCommand::SetVolume(lin));
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_set_loop_status(move |_, status| {
                        with_engine(&w, |p| p.set_repeat(loop_to_repeat(status)));
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_set_shuffle(move |_, shuffle| {
                        with_engine(&w, |p| p.set_shuffle(shuffle));
                    });
                }
                player.connect_quit(|_| {
                    gtk4::glib::MainContext::default().invoke(|| {
                        use gtk4::prelude::*;
                        if let Some(app) = gtk4::gio::Application::default()
                            .and_then(|a| a.downcast::<gtk4::Application>().ok())
                        {
                            for win in app.windows() {
                                win.close();
                            }
                        }
                    });
                });

                let bounds_state = Arc::clone(&bounds_thread);
                let mut track_seq: u64 = 0;
                let run_task = player.run();
                let local = tokio::task::LocalSet::new();
                local
                    .run_until(async move {
                        let _server_task = tokio::task::spawn_local(run_task);
                        while let Some(cmd) = cmd_rx.recv().await {
                            match cmd {
                                MprisCommand::SetStatus(status) => {
                                    let _ = player.set_playback_status(status).await;
                                }
                                MprisCommand::SetMetadata {
                                    title,
                                    artist,
                                    album,
                                    duration_frames,
                                    sample_rate,
                                    path,
                                    cue_start,
                                } => {
                                    track_seq += 1;
                                    let tid_string =
                                        format!("/io/github/muktosur/Muktosur/Track/{track_seq}");
                                    let len_micros = if sample_rate > 0 && duration_frames > 0 {
                                        frames_to_micros(duration_frames, sample_rate)
                                    } else {
                                        -1
                                    };
                                    if let Ok(mut g) = bounds_state.lock() {
                                        g.track_id = Some(tid_string.clone());
                                        g.cue_start = cue_start;
                                        g.length_micros = len_micros;
                                    }
                                    let mut builder = Metadata::builder().title(title);
                                    builder = builder.trackid(
                                        TrackId::try_from(tid_string)
                                            .unwrap_or(TrackId::NO_TRACK),
                                    );
                                    if !artist.is_empty() {
                                        builder = builder.artist([artist]);
                                    }
                                    if !album.is_empty() {
                                        builder = builder.album(album);
                                    }
                                    if len_micros >= 0 {
                                        builder = builder.length(Time::from_micros(len_micros));
                                    }
                                    if !path.is_empty() && path.starts_with('/') {
                                        builder = builder.url(path_to_file_uri(&path));
                                    }
                                    let _ = player.set_metadata(builder.build()).await;
                                }
                                MprisCommand::Seeked {
                                    position_frames,
                                    sample_rate,
                                } => {
                                    if sample_rate > 0 {
                                        let micros = frames_to_micros(position_frames, sample_rate);
                                        player.set_position(Time::from_micros(micros));
                                        let _ = player.seeked(Time::from_micros(micros)).await;
                                    }
                                }
                                MprisCommand::SetVolume(v) => {
                                    let _ = player.set_volume(v).await;
                                }
                                MprisCommand::SetLoopStatus(status) => {
                                    let _ = player.set_loop_status(status).await;
                                }
                                MprisCommand::SetShuffle(shuffle) => {
                                    let _ = player.set_shuffle(shuffle).await;
                                }
                                MprisCommand::SetPosition {
                                    position_frames,
                                    sample_rate,
                                } => {
                                    if sample_rate > 0 {
                                        let micros = frames_to_micros(position_frames, sample_rate);
                                        player.set_position(Time::from_micros(micros));
                                    }
                                }
                            }
                        }
                    })
                    .await;
            });
        });
        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(tx) => Some(Self {
                tx: Some(tx),
                handle: Some(handle),
            }),
            Err(_) => {
                eprintln!("muktosur: MPRIS init timed out; continuing without MPRIS");
                None
            }
        }
    }

    pub fn set_playback_status(&self, state: PlayerState) {
        let status = match state {
            PlayerState::Playing | PlayerState::Seeking => PlaybackStatus::Playing,
            PlayerState::Paused => PlaybackStatus::Paused,
            PlayerState::Stopped | PlayerState::Ended => PlaybackStatus::Stopped,
        };
        if let Some(tx) = &self.tx {
            let _ = tx.send(MprisCommand::SetStatus(status));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_metadata(
        &self,
        title: &str,
        artist: &str,
        album: &str,
        duration_frames: u64,
        sample_rate: u32,
        path: &str,
        cue_start: u64,
    ) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(MprisCommand::SetMetadata {
                title: title.to_string(),
                artist: artist.to_string(),
                album: album.to_string(),
                duration_frames,
                sample_rate,
                path: path.to_string(),
                cue_start,
            });
        }
    }

    pub fn seeked(&self, position_frames: u64, sample_rate: u32) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(MprisCommand::Seeked {
                position_frames,
                sample_rate,
            });
        }
    }

    pub fn set_position(&self, position_frames: u64, sample_rate: u32) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(MprisCommand::SetPosition {
                position_frames,
                sample_rate,
            });
        }
    }

    pub fn set_volume(&self, volume: f64) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(MprisCommand::SetVolume(volume));
        }
    }

    pub fn set_loop_status(&self, mode: RepeatMode) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(MprisCommand::SetLoopStatus(repeat_to_loop(mode)));
        }
    }

    pub fn set_shuffle(&self, shuffle: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(MprisCommand::SetShuffle(shuffle));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_percent_encodes_spaces_and_special_chars() {
        assert_eq!(
            path_to_file_uri("/music/01 - My Song #1 (100%).flac"),
            "file:///music/01%20-%20My%20Song%20%231%20%28100%25%29.flac"
        );
    }
}
