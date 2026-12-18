//! Interactive Phase 1/2 transport test driver.
//!
//!   player_cli <audio-file> [more-files...] [--out alsa:<dev>|pipewire:[<target>]|pulse:|raw:<path>|null]
//!
//! With multiple files they form a queue and advance gaplessly when
//! formats match; ALSA output is reopened only on format changes.
//!
//! Commands on stdin, one per line:
//!   pause | resume | stop | seek <frames> | play <path> | pos | quit

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use muktosur_audio::decode::SymphoniaDecoder;
use muktosur_audio::engine::{Player, PlayerConfig};
#[cfg(any(feature = "alsa", feature = "pulse", feature = "pipewire"))]
use muktosur_audio::output::DualOutputFactory;
use muktosur_audio::output::{FileOutput, NullOutput};
use muktosur_core::dsp::ReplayGainMode;

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

fn make_player(
    out_arg: &str,
    info: muktosur_core::StreamInfo,
    config: PlayerConfig,
) -> Result<Player, BoxErr> {
    if let Some(path) = out_arg.strip_prefix("raw:") {
        let out = FileOutput::create(Path::new(path), info.channels.max(1))?;
        return Ok(Player::with_config(Box::new(out), config));
    }
    if out_arg == "pipewire" || out_arg.starts_with("pipewire:") {
        #[cfg(feature = "pipewire")]
        {
            return Ok(Player::with_factory(
                Box::new(DualOutputFactory::new(out_arg, false)),
                config,
            ));
        }
        #[cfg(not(feature = "pipewire"))]
        {
            return Err(
                "PipeWire output needs --features pipewire (and libpipewire-0.3-dev)".into(),
            );
        }
    }
    if out_arg == "pulse" || out_arg.starts_with("pulse:") {
        #[cfg(feature = "pulse")]
        {
            return Ok(Player::with_factory(
                Box::new(DualOutputFactory::new("pulse", false)),
                config,
            ));
        }
        #[cfg(not(feature = "pulse"))]
        {
            return Err("pulse output needs --features pulse (and libpulse-dev)".into());
        }
    }
    let alsa_device = out_arg
        .strip_prefix("alsa:")
        .or_else(|| (out_arg == "alsa").then_some("default"));
    if let Some(device) = alsa_device {
        #[cfg(feature = "alsa")]
        {
            return Ok(Player::with_factory(
                Box::new(DualOutputFactory::new(device, true).with_log_alsa_negotiated(true)),
                config,
            ));
        }
        #[cfg(not(feature = "alsa"))]
        {
            let _ = device;
            return Err("ALSA output needs --features alsa (and libasound2-dev)".into());
        }
    }
    Ok(Player::with_config(
        Box::new(NullOutput::new(info.channels.max(1))),
        config,
    ))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut paths: Vec<String> = Vec::new();
    let mut out_arg = "null".to_string();
    let mut volume_db: f64 = 0.0;
    let mut rg_preamp: f64 = 0.0;
    let mut rg_mode = ReplayGainMode::Off;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--out" | "--volume-db" | "--rg" | "--rg-preamp" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("missing value for {arg}");
                    return ExitCode::from(2);
                };
                match arg {
                    "--out" => out_arg = val.clone(),
                    "--volume-db" => match val.parse::<f64>() {
                        Ok(v) if v.is_finite() => volume_db = v.clamp(-60.0, 24.0),
                        _ => {
                            eprintln!("invalid --volume-db value: {val}");
                            return ExitCode::from(2);
                        }
                    },
                    "--rg-preamp" => match val.parse::<f64>() {
                        Ok(v) if v.is_finite() => rg_preamp = v.clamp(-24.0, 24.0),
                        _ => {
                            eprintln!("invalid --rg-preamp value: {val}");
                            return ExitCode::from(2);
                        }
                    },
                    "--rg" => {
                        rg_mode = match val.as_str() {
                            "off" => ReplayGainMode::Off,
                            "track" => ReplayGainMode::Track,
                            "album" => ReplayGainMode::Album,
                            _ => {
                                eprintln!("invalid --rg mode (expected off|track|album): {val}");
                                return ExitCode::from(2);
                            }
                        };
                    }
                    _ => unreachable!(),
                }
                i += 2;
            }
            _ if arg.starts_with("--") => {
                eprintln!("unknown option: {arg}");
                return ExitCode::from(2);
            }
            _ => {
                paths.push(args[i].clone());
                i += 1;
            }
        }
    }
    if paths.is_empty() {
        eprintln!(
            "usage: player_cli <audio-file> [more-files...] \
             [--out alsa:<dev>|pipewire:[<target>]|pulse:|raw:<path>|null] \
             [--volume-db <N>] [--rg off|track|album] [--rg-preamp <N>]"
        );
        return ExitCode::from(2);
    }

    // Probe the first file's info only for fixed outputs (raw/null),
    // which need its channel count. Factory outputs negotiate per track,
    // so a bad first file must not abort before the engine's
    // skip-on-error can do its job.
    let needs_probe = out_arg.starts_with("raw:")
        || !(out_arg == "pipewire"
            || out_arg.starts_with("pipewire:")
            || out_arg == "pulse"
            || out_arg.starts_with("pulse:")
            || out_arg == "alsa"
            || out_arg.starts_with("alsa:"));
    let info = match SymphoniaDecoder::open(Path::new(&paths[0])) {
        Ok(d) => d.stream_info(),
        Err(e) if needs_probe => {
            eprintln!("probe: {e}");
            return ExitCode::FAILURE;
        }
        Err(_) => muktosur_core::StreamInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            replaygain_track_db: None,
            replaygain_album_db: None,
            replaygain_peak: None,
        },
    };

    let config = PlayerConfig {
        volume_db,
        replaygain_mode: rg_mode,
        replaygain_preamp_db: rg_preamp,
        ..Default::default()
    };
    let player = match make_player(&out_arg, info, config) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("output: {e}");
            return ExitCode::FAILURE;
        }
    };

    if paths.len() > 1 {
        player.play_queue(paths.iter().map(PathBuf::from).collect());
        println!(
            "playing queue of {} files — commands: pause|resume|stop|seek <frames>|play <path>|pos|quit",
            paths.len()
        );
    } else {
        player.play(&paths[0]);
        println!(
            "playing {} — commands: pause|resume|stop|seek <frames>|play <path>|pos|quit",
            paths[0]
        );
    }

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        match line {
            "" => continue,
            "pause" => player.pause(),
            "resume" => player.resume(),
            "stop" => player.stop(),
            "pos" => {}
            "quit" | "exit" => break,
            _ if line.starts_with("vol ") => match line[4..].trim().parse::<f64>() {
                Ok(db) => player.set_volume_db(db),
                Err(_) => eprintln!("vol: need dB number, got {line:?}"),
            },
            _ if line.starts_with("seek ") => match line[5..].trim().parse::<u64>() {
                Ok(frames) => player.seek(frames),
                Err(_) => eprintln!("seek: need a frame number, got {line:?}"),
            },
            _ if line.starts_with("play ") => player.play(line[5..].trim()),
            _ => {
                eprintln!("unknown command {line:?} (pause|resume|stop|seek N|play PATH|pos|quit)")
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        let idx = player
            .current_index()
            .map(|idx| idx.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "state={:?} index={idx} position_frames={}",
            player.state(),
            player.position_frames()
        );
    }

    let (state, pos) = (player.state(), player.position_frames());
    player.shutdown();
    println!("quit: state={state:?} position_frames={pos}");
    ExitCode::SUCCESS
}
