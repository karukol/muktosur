//! Phase 1 slice CLI: stream-decode a file to a raw-i32 file or nowhere.
//!
//!   play_file <audio-file> [--out <raw-i32-output>]
//!
//! Without --out the samples are counted and discarded (NullOutput),
//! which still exercises decode thread → ring → output thread.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use muktosur_audio::decode::SymphoniaDecoder;
use muktosur_audio::engine::play_stream;
use muktosur_audio::output::{FileOutput, NullOutput, Output};

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

#[cfg(feature = "alsa")]
fn create_alsa_output(
    device: &str,
    info: muktosur_core::StreamInfo,
) -> Result<(Box<dyn Output>, String), BoxErr> {
    let out = muktosur_audio::output_alsa::AlsaOutput::open(device, info)?;
    let desc = out.negotiated_description();
    Ok((Box::new(out), desc))
}

#[cfg(not(feature = "alsa"))]
fn create_alsa_output(
    _device: &str,
    _info: muktosur_core::StreamInfo,
) -> Result<(Box<dyn Output>, String), BoxErr> {
    Err("ALSA output needs --features alsa (and libasound2-dev)".into())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: play_file <audio-file> [--out <raw-i32-output>|alsa:<device>]");
        return ExitCode::from(2);
    };
    let out_path: Option<PathBuf> = args
        .windows(2)
        .find(|w| w[0] == "--out")
        .map(|w| PathBuf::from(&w[1]));

    let decoder = match SymphoniaDecoder::open(Path::new(path)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("open: {e}");
            return ExitCode::FAILURE;
        }
    };
    let info = decoder.stream_info();

    let mut output: Box<dyn Output> = if let Some(device) = out_path
        .as_ref()
        .and_then(|p| p.to_str())
        .and_then(|s| s.strip_prefix("alsa:"))
    {
        match create_alsa_output(device, info) {
            Ok((o, desc)) => {
                println!("ALSA negotiated: {desc}");
                o
            }
            Err(e) => {
                eprintln!("alsa open: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        match &out_path {
            Some(p) => match FileOutput::create(p, info.channels) {
                Ok(f) => Box::new(f),
                Err(e) => {
                    eprintln!("create output: {e}");
                    return ExitCode::FAILURE;
                }
            },
            None => Box::new(NullOutput::new(info.channels)),
        }
    };

    match play_stream(decoder, output.as_mut()) {
        Ok(stats) => {
            println!(
                "played {} frames ({} ch, {} Hz, {}-bit) -> {}",
                stats.frames_played,
                stats.info.channels,
                stats.info.sample_rate,
                stats.info.bits_per_sample,
                out_path
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "null".to_string())
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("play: {e}");
            ExitCode::FAILURE
        }
    }
}
