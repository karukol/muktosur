use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: probe_decode <audio-file>");
        return ExitCode::from(2);
    };
    match muktosur_audio::decode::probe_decode(Path::new(&path)) {
        Ok(r) => {
            println!(
                "sample_rate={} channels={} bits_per_sample={} total_frames={}",
                r.sample_rate, r.channels, r.bits_per_sample, r.total_frames
            );
            println!("first_samples={:?}", r.first_samples);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("probe_decode: {e}");
            ExitCode::FAILURE
        }
    }
}
