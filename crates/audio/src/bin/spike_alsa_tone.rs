//! Spike A (Phase 0): play a 1-second 440 Hz tone straight to an ALSA
//! hardware device with no plug layer, so we can confirm the negotiated
//! format/rate and read back real hw_params.
//!
//! Build (needs libasound2-dev):
//!   cargo run -p muktosur-audio --features alsa --bin spike_alsa_tone -- hw:CARD=PCH,DEV=0

#[cfg(feature = "alsa")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use alsa::pcm::{Access, Format, HwParams};
    use alsa::{Direction, ValueOr, PCM};

    let device = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "hw:CARD=PCH,DEV=0".to_string());

    let pcm = PCM::new(&device, Direction::Playback, false)?;
    let hw = HwParams::any(&pcm)?;
    hw.set_access(Access::RWInterleaved)?;
    hw.set_format(Format::S16LE)?;
    hw.set_channels(2)?;
    let rate = hw.set_rate_near(48_000, ValueOr::Nearest)?;
    pcm.hw_params(&hw)?;

    println!("device={device} negotiated_rate={rate}");
    // Cross-check what the device actually accepted.
    let current = pcm.hw_params_current()?;
    println!(
        "hw_params: rate={:?} channels={:?} format={:?}",
        current.get_rate(),
        current.get_channels(),
        current.get_format()
    );

    // 1 second of 440 Hz stereo sine at 48 kHz, i16.
    let mut buf = vec![0i16; 48_000 * 2];
    for (i, frame) in buf.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let t = i as f64 / 48_000.0;
        let v = (440.0 * std::f64::consts::TAU * t).sin() * 0.25;
        let s = (v * i16::MAX as f64) as i16;
        frame[0] = s;
        frame[1] = s;
    }

    let io = pcm.io_i16()?;
    let mut written = 0usize;
    while written < buf.len() / 2 {
        written += io.writei(&buf[written * 2..])?;
    }
    pcm.drain()?;
    println!("played {} frames", written);
    Ok(())
}

#[cfg(not(feature = "alsa"))]
fn main() {
    println!("spike_alsa_tone needs --features alsa and libasound2-dev installed:");
    println!("  sudo apt install -y libasound2-dev");
    println!("  cargo run -p muktosur-audio --features alsa --bin spike_alsa_tone");
}
