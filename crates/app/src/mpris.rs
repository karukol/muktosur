//! MPRIS D-Bus integration (media keys, desktop widgets).
//!
//! The mpris-server `Player` is `!Send` (Rc-based local server), so it
//! lives entirely on its own tokio current-thread runtime thread.
//! Callbacks drive the engine through a `Weak<Player>`; the GTK thread
//! pushes state changes back through a tokio mpsc command channel.

use std::sync::Weak;

use mpris_server::{Metadata, PlaybackStatus, Player as MprisPlayer, Time};
use muktosur_audio::engine::{Player, PlayerState};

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
}

pub struct MprisHandle {
    tx: tokio::sync::mpsc::Sender<MprisCommand>,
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

impl MprisHandle {
    pub fn spawn(engine: Weak<Player>) -> Option<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            runtime.block_on(async move {
                let player = match MprisPlayer::builder("Muktosur")
                    .can_play(true)
                    .can_pause(true)
                    .can_seek(true)
                    .can_go_next(true)
                    .can_go_previous(true)
                    .can_quit(true)
                    .playback_status(PlaybackStatus::Stopped)
                    .build()
                    .await
                {
                    Ok(p) => p,
                    Err(_) => return,
                };
                let _ = player.set_identity("Muktosur").await;

                {
                    let w = engine.clone();
                    player.connect_play(move |_| {
                        if let Some(p) = w.upgrade() {
                            toggle_play(&p);
                        }
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_pause(move |_| {
                        if let Some(p) = w.upgrade() {
                            p.pause();
                        }
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_play_pause(move |_| {
                        if let Some(p) = w.upgrade() {
                            toggle_play(&p);
                        }
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_stop(move |_| {
                        if let Some(p) = w.upgrade() {
                            p.stop();
                        }
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_next(move |_| {
                        if let Some(p) = w.upgrade() {
                            p.next();
                        }
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_previous(move |_| {
                        if let Some(p) = w.upgrade() {
                            p.prev();
                        }
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_seek(move |_, offset: Time| {
                        if let Some(p) = w.upgrade() {
                            let rate = p
                                .current_info()
                                .map(|i| i.sample_rate as i64)
                                .unwrap_or(48_000);
                            let cur = p.position_frames() as i64;
                            let target = cur + offset.as_micros().saturating_mul(rate) / 1_000_000;
                            p.seek(target.max(0) as u64);
                        }
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_set_position(move |_, _track_id, pos: Time| {
                        if let Some(p) = w.upgrade() {
                            let target = position_to_frames(&p, pos.as_micros());
                            p.seek(target);
                        }
                    });
                }
                {
                    let w = engine.clone();
                    player.connect_set_volume(move |_, volume: f64| {
                        if let Some(p) = w.upgrade() {
                            let db = if volume > 0.0 {
                                20.0 * volume.log10()
                            } else {
                                -60.0
                            };
                            p.set_volume_db(db.clamp(-60.0, 12.0));
                        }
                    });
                }
                player.connect_quit(|_| {
                    gtk4::glib::MainContext::default().invoke(|| std::process::exit(0));
                });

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
                                        let mut builder = Metadata::builder().title(title);
                                        if !artist.is_empty() {
                                            builder = builder.artist([artist]);
                                        }
                                        if !album.is_empty() {
                                            builder = builder.album(album);
                                        }
                                        if sample_rate > 0 && duration_frames > 0 {
                                            let micros = (duration_frames as i64) * 1_000_000
                                                / sample_rate as i64;
                                            builder = builder.length(Time::from_micros(micros));
                                        }
                                        if !path.is_empty() {
                                            builder = builder.url(format!("file://{path}"));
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
        ready_rx.recv().ok().map(|tx| Self { tx })
    }

    pub fn set_playback_status(&self, state: PlayerState) {
        let status = match state {
            PlayerState::Playing | PlayerState::Seeking => PlaybackStatus::Playing,
            PlayerState::Paused => PlaybackStatus::Paused,
            PlayerState::Stopped | PlayerState::Ended => PlaybackStatus::Stopped,
        };
        let _ = self.tx.try_send(MprisCommand::SetStatus(status));
    }

    pub fn set_metadata(
        &self,
        title: &str,
        artist: &str,
        album: &str,
        duration_frames: u64,
        sample_rate: u32,
        path: &str,
    ) {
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
}
