//! MPRIS D-Bus integration (media keys, desktop widgets).
//!
//! The mpris-server `Player` is `!Send` (Rc-based local server), so it
//! lives entirely on its own tokio current-thread runtime thread.
//! Callbacks drive the engine through a `Weak<Player>`; the GTK thread
//! pushes state changes back through a tokio mpsc command channel.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use mpris_server::{LoopStatus, Metadata, PlaybackStatus, Player as MprisPlayer, Time, TrackId};
use muktosur_audio::engine::{Player, PlayerState, RepeatMode};

enum MprisCommand {
    SetStatus(PlaybackStatus),
    SetMetadata {
        title: String,
        artist: String,
        album: String,
        duration_frames: u64,
        sample_rate: u32,
        path: String,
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
    tx: tokio::sync::mpsc::Sender<MprisCommand>,
    cue_start: Arc<AtomicU64>,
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

fn position_to_frames(p: &Player, micros: i64) -> u64 {
    let rate = p
        .current_info()
        .map(|i| i.sample_rate as i64)
        .unwrap_or(48_000);
    (micros.saturating_mul(rate) / 1_000_000).max(0) as u64
}

fn with_engine(slot: &Arc<Mutex<Weak<Player>>>, f: impl FnOnce(&Player)) {
    if let Some(p) = slot.lock().ok().and_then(|g| g.upgrade()) {
        f(&p);
    }
}

impl MprisHandle {
    pub fn spawn(engine: Arc<Mutex<Weak<Player>>>) -> Option<Self> {
        let cue_start = Arc::new(AtomicU64::new(0));
        let cue_start_thread = Arc::clone(&cue_start);
        // Current advertised track id + segment length (micros, -1 = unknown),
        // shared with the seek/set-position callbacks for validation.
        let current_track_id = Arc::new(Mutex::new(None::<String>));
        let length_micros = Arc::new(AtomicI64::new(-1));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let track_id_thread = Arc::clone(&current_track_id);
        let length_thread = Arc::clone(&length_micros);
        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            runtime.block_on(async move {
                // Flatpak's D-Bus proxy only auto-allows MPRIS names derived
                // from the app id; the sandbox sets MUKTOSUR_MPRIS_NAME to
                // the app id so org.mpris.MediaPlayer2.<appid> is ownable.
                let mpris_name = std::env::var("MUKTOSUR_MPRIS_NAME")
                    .unwrap_or_else(|_| "Muktosur".to_string());
                let player = match MprisPlayer::builder(&mpris_name)
                    .can_play(true)
                    .can_pause(true)
                    .can_seek(true)
                    .can_go_next(true)
                    .can_go_previous(true)
                    .can_quit(true)
                    .playback_status(PlaybackStatus::Stopped)
                    .loop_status(LoopStatus::None)
                    .shuffle(false)
                    .build()
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("muktosur: MPRIS init failed ({e}); continuing without MPRIS");
                        return;
                    }
                };
                eprintln!(
                    "muktosur: MPRIS player ready as org.mpris.MediaPlayer2.{mpris_name} \
                     (DBUS_SESSION_BUS_ADDRESS={:?})",
                    std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default()
                );
                let _ = player.set_identity("Muktosur").await;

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
                    let cs = Arc::clone(&cue_start_thread);
                    let len_micros = Arc::clone(&length_thread);
                    player.connect_seek(move |_, offset: Time| {
                        with_engine(&w, |p| {
                            let rate = p
                                .current_info()
                                .map(|i| i.sample_rate as i64)
                                .unwrap_or(48_000);
                            let min_frame = cs.load(Ordering::SeqCst) as i64;
                            let cur = p.position_frames() as i64;
                            let mut target =
                                cur + offset.as_micros().saturating_mul(rate) / 1_000_000;
                            target = target.max(min_frame);
                            let len = len_micros.load(Ordering::SeqCst);
                            if len >= 0 {
                                let max_frame = min_frame + len.saturating_mul(rate) / 1_000_000;
                                target = target.min(max_frame);
                            }
                            p.seek(target as u64);
                        });
                    });
                }
                {
                    let w = engine.clone();
                    let cs = Arc::clone(&cue_start_thread);
                    let tid = Arc::clone(&track_id_thread);
                    let len_micros = Arc::clone(&length_thread);
                    player.connect_set_position(move |_, track_id, pos: Time| {
                        // Spec: ignore positions addressed to a stale track.
                        let current = tid.lock().ok().and_then(|g| g.clone());
                        if current.as_deref() != Some(track_id.as_str()) {
                            return;
                        }
                        with_engine(&w, |p| {
                            let base = cs.load(Ordering::SeqCst);
                            let mut micros = pos.as_micros().max(0);
                            let len = len_micros.load(Ordering::SeqCst);
                            if len >= 0 {
                                micros = micros.min(len);
                            }
                            let target = base + position_to_frames(p, micros);
                            p.seek(target);
                        });
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_set_volume(move |_, volume: f64| {
                        with_engine(&w, |p| {
                            let db = if volume > 0.0 {
                                20.0 * volume.log10()
                            } else {
                                -60.0
                            };
                            p.set_volume_db(db.clamp(-60.0, 12.0));
                        });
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
                            app.quit();
                        }
                    });
                });

                let track_id_state = Arc::clone(&track_id_thread);
                let length_state = Arc::clone(&length_thread);
                let mut track_seq: u64 = 0;
                let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<MprisCommand>(32);
                if ready_tx.send(cmd_tx).is_err() {
                    return;
                }
                let run_task = player.run();
                let local = tokio::task::LocalSet::new();
                local
                    .run_until(async move {
                        tokio::task::spawn_local(run_task);
                        tokio::task::spawn_local(async move {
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
                                    } => {
                                        track_seq += 1;
                                        let tid_string =
                                            format!("/org/mpris/MediaPlayer2/Track/{track_seq}");
                                        if let Ok(mut slot) = track_id_state.lock() {
                                            *slot = Some(tid_string.clone());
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
                                        if sample_rate > 0 && duration_frames > 0 {
                                            let micros = (duration_frames as i64) * 1_000_000
                                                / sample_rate as i64;
                                            length_state.store(micros, Ordering::SeqCst);
                                            builder = builder.length(Time::from_micros(micros));
                                        } else {
                                            length_state.store(-1, Ordering::SeqCst);
                                        }
                                        if !path.is_empty() {
                                            builder = builder.url(path_to_file_uri(&path));
                                        }
                                        let _ = player.set_metadata(builder.build()).await;
                                    }
                                    MprisCommand::Seeked {
                                        position_frames,
                                        sample_rate,
                                    } => {
                                        if sample_rate > 0 {
                                            let micros = (position_frames as i64) * 1_000_000
                                                / sample_rate as i64;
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
                                            let micros = (position_frames as i64) * 1_000_000
                                                / sample_rate as i64;
                                            player.set_position(Time::from_micros(micros));
                                        }
                                    }
                                }
                            }
                        });
                        std::future::pending::<()>().await;
                    })
                    .await;
            });
        });
        ready_rx.recv().ok().map(|tx| Self { tx, cue_start })
    }

    pub fn set_playback_status(&self, state: PlayerState) {
        let status = match state {
            PlayerState::Playing | PlayerState::Seeking => PlaybackStatus::Playing,
            PlayerState::Paused => PlaybackStatus::Paused,
            PlayerState::Stopped | PlayerState::Ended => PlaybackStatus::Stopped,
        };
        let _ = self.tx.try_send(MprisCommand::SetStatus(status));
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
        self.cue_start.store(cue_start, Ordering::SeqCst);
        let _ = self.tx.try_send(MprisCommand::SetMetadata {
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            duration_frames,
            sample_rate,
            path: path.to_string(),
        });
    }

    pub fn seeked(&self, position_frames: u64, sample_rate: u32) {
        let _ = self.tx.try_send(MprisCommand::Seeked {
            position_frames,
            sample_rate,
        });
    }

    pub fn set_position(&self, position_frames: u64, sample_rate: u32) {
        let _ = self.tx.try_send(MprisCommand::SetPosition {
            position_frames,
            sample_rate,
        });
    }

    pub fn set_volume(&self, volume: f64) {
        let _ = self.tx.try_send(MprisCommand::SetVolume(volume));
    }

    pub fn set_loop_status(&self, mode: RepeatMode) {
        let _ = self
            .tx
            .try_send(MprisCommand::SetLoopStatus(repeat_to_loop(mode)));
    }

    pub fn set_shuffle(&self, shuffle: bool) {
        let _ = self.tx.try_send(MprisCommand::SetShuffle(shuffle));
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
