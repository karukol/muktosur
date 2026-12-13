//! Interactive Phase 1/2 transport test driver.
//!
//!   player_cli <audio-file> [more-files...] [--out alsa:<device>|null]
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
use muktosur_audio::output::{FileOutput, NullOutput, Output, OutputFactory};
use muktosur_core::dsp::ReplayGainMode;

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

#[cfg(feature = "alsa")]
struct DualFactory {
    device: String,
    exclusive: bool,
}

#[cfg(feature = "alsa")]
impl OutputFactory for DualFactory {
    fn open(
        &mut self,
        info: muktosur_core::StreamInfo,
    ) -> muktosur_audio::output::Result<Box<dyn Output>> {
        if self.device == "pulse" || (self.device.starts_with("hw:") && !self.exclusive) {
            #[cfg(feature = "pulse")]
            {
                return Ok(Box::new(muktosur_audio::output_pulse::PulseOutput::open(
                    info,
                )?));
            }
            #[cfg(not(feature = "pulse"))]
            {
                return Err("pulse output needs --features pulse".into());
            }
        }
        match muktosur_audio::output_alsa::AlsaOutput::open(&self.device, info) {
            Ok(out) => {
                println!("ALSA negotiated: {}", out.negotiated_description());
                Ok(Box::new(out))
            }
            Err(e) => {
                if self.device.starts_with("hw:") {
                    eprintln!(
                        "ALSA {} failed ({e}); falling back to shared Pulse output",
                        self.device
                    );
                    #[cfg(feature = "pulse")]
                    {
                        return Ok(Box::new(muktosur_audio::output_pulse::PulseOutput::open(
                            info,
                        )?));
                    }
                    #[cfg(not(feature = "pulse"))]
                    {
                        return Err(e);
                    }
                }
                Err(e)
            }
        }
    }
}

fn make_player(
    out_arg: &str,
    info: muktosur_core::StreamInfo,
    config: PlayerConfig,
) -> Result<Player, BoxErr> {
    if let Some(path) = out_arg.strip_prefix("raw:") {
        let out = FileOutput::create(Path::new(path), info.channels.max(1))?;
        return Ok(Player::with_config(Box::new(out), config));
    }
    if out_arg.starts_with("pulse:") {
        #[cfg(feature = "pulse")]
        {
            return Ok(Player::with_factory(
                Box::new(DualFactory {
                    device: "pulse".to_string(),
                    exclusive: false,
                }),
                config,
            ));
        }
        #[cfg(not(feature = "pulse"))]
        {
            return Err("pulse output needs --features pulse (and libpulse-dev)".into());
        }
    }
    if let Some(device) = out_arg.strip_prefix("alsa:") {
        #[cfg(feature = "alsa")]
        {
            return Ok(Player::with_factory(
                Box::new(DualFactory {
                    device: device.to_string(),
                    exclusive: true,
                }),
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
    let mut i = 0;
    while i < args.len() {
        if matches!(
            args[i].as_str(),
            "--out" | "--volume-db" | "--rg" | "--rg-preamp"
        ) {
            if args[i] == "--out" {
                if let Some(v) = args.get(i + 1) {
                    out_arg = v.clone();
                }
            }
            i += 2;
        } else if args[i].starts_with("--") {
            i += 1;
        } else {
            paths.push(args[i].clone());
            i += 1;
        }
    }
    if paths.is_empty() {
        eprintln!("usage: player_cli <audio-file> [more-files...] [--out alsa:<device>|null]");
        return ExitCode::from(2);
    }

    // Probe first file's info (used for the fixed null output's channel
    // count; the ALSA factory negotiates per track instead).
    let info = match SymphoniaDecoder::open(Path::new(&paths[0])) {
        Ok(d) => d.stream_info(),
        Err(e) => {
            eprintln!("probe: {e}");
            return ExitCode::FAILURE;
        }
    };

    let volume_db: f64 = args
        .windows(2)
        .find(|w| w[0] == "--volume-db")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(0.0);
    let rg_preamp: f64 = args
        .windows(2)
        .find(|w| w[0] == "--rg-preamp")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(0.0);
    let rg_mode = match args
        .windows(2)
        .find(|w| w[0] == "--rg")
        .map(|w| w[1].as_str())
    {
        Some("track") => ReplayGainMode::Track,
        Some("album") => ReplayGainMode::Album,
        _ => ReplayGainMode::Off,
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
