#![cfg(feature = "alsa")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use muktosur_audio::engine::{Player, PlayerConfig, PlayerState};
use muktosur_audio::output::OutputFactory;
use muktosur_audio::output_alsa::AlsaOutput;
use muktosur_core::StreamInfo;

struct LoopbackFactory {
    device: String,
    opens: Arc<AtomicU64>,
}

impl OutputFactory for LoopbackFactory {
    fn open(
        &mut self,
        info: StreamInfo,
    ) -> muktosur_audio::output::Result<Box<dyn muktosur_audio::output::Output>> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        // No ReserveDevice1 side-effects on the loopback card.
        Ok(Box::new(AlsaOutput::open_with_reservation(
            &self.device,
            info,
            None,
        )?))
    }
}

fn find_loopback_card() -> Option<u32> {
    let text = std::fs::read_to_string("/proc/asound/cards").ok()?;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(idx_str) = parts.next() else {
            continue;
        };
        let Ok(idx) = idx_str.parse::<u32>() else {
            continue;
        };
        if let Some(rest) = line.split('[').nth(1) {
            if let Some(id) = rest.split(']').next() {
                if id.trim() == "Loopback" {
                    return Some(idx);
                }
            }
        }
    }
    None
}

fn sine_samples(start_frame: usize, frames: usize) -> Vec<i16> {
    let mut out = Vec::with_capacity(frames * 2);
    for f in 0..frames {
        let t = (start_frame + f) as f64 / 48_000.0;
        let v = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 16_384.0).round() as i16;
        out.push(v);
        out.push(v);
    }
    out
}

fn write_wav16(samples: &[i16], tag: &str) -> PathBuf {
    let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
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
    let path = std::env::temp_dir().join(format!(
        "muktosur-aloop-test-{}-{tag}.wav",
        std::process::id()
    ));
    std::fs::write(&path, out).unwrap();
    path
}

fn open_capture(device: &str) -> PCM {
    let pcm = PCM::new(device, Direction::Capture, false).expect("open loopback capture");
    {
        let hw = HwParams::any(&pcm).expect("hwparams");
        hw.set_access(Access::RWInterleaved).unwrap();
        hw.set_format(Format::S16LE).unwrap();
        assert_eq!(hw.set_channels_near(2).unwrap(), 2);
        assert_eq!(hw.set_rate_near(48_000, ValueOr::Nearest).unwrap(), 48_000);
        let _ = hw.set_buffer_time_near(200_000, ValueOr::Nearest);
        let _ = hw.set_period_time_near(25_000, ValueOr::Nearest);
        pcm.hw_params(&hw).unwrap();
    }
    pcm.prepare().unwrap();
    pcm.start().unwrap();
    pcm
}

#[test]
#[ignore = "needs snd-aloop (sudo modprobe snd-aloop)"]
fn snd_aloop_bit_perfect_gapless_capture() {
    let Some(card) = find_loopback_card() else {
        eprintln!("skipping: snd-aloop not loaded (sudo modprobe snd-aloop)");
        return;
    };
    let playback_dev = format!("hw:{card},0,0");
    let capture_dev = format!("hw:{card},1,0");

    let frames_per_track = 48_000usize;
    // Start at phase frame 1 so frame 0 is non-zero and alignment is exact.
    let s1 = sine_samples(1, frames_per_track);
    let s2 = sine_samples(1 + frames_per_track, frames_per_track);
    let expected: Vec<i16> = s1.iter().chain(s2.iter()).copied().collect();
    let t1 = write_wav16(&s1, "t1");
    let t2 = write_wav16(&s2, "t2");

    let capture_pcm = open_capture(&capture_dev);
    let stop_cap = Arc::new(AtomicBool::new(false));
    let stop_cap_worker = Arc::clone(&stop_cap);
    let target_samples = expected.len();

    let cap_handle = std::thread::spawn(move || -> Vec<i16> {
        let mut captured = Vec::with_capacity(target_samples + 8192);
        let mut chunk = vec![0i16; 2048 * 2];
        let deadline = Instant::now() + Duration::from_secs(25);
        let mut started = false;
        while Instant::now() < deadline {
            if stop_cap_worker.load(Ordering::SeqCst) && captured.len() >= target_samples {
                break;
            }
            match capture_pcm.wait(Some(100)) {
                Ok(true) => {
                    let io = capture_pcm.io_i16().unwrap();
                    match io.readi(&mut chunk) {
                        Ok(frames) => {
                            let slice = &chunk[..frames * 2];
                            if !started {
                                if let Some(first_nz) = slice.iter().position(|&s| s != 0) {
                                    // Align to frame boundary.
                                    let frame_off = first_nz / 2 * 2;
                                    captured.extend_from_slice(&slice[frame_off..]);
                                    started = true;
                                }
                            } else {
                                captured.extend_from_slice(slice);
                            }
                            if captured.len() >= target_samples {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = capture_pcm.try_recover(e, true);
                        }
                    }
                }
                Ok(false) => {
                    if stop_cap_worker.load(Ordering::SeqCst) {
                        break;
                    }
                }
                Err(e) => {
                    let _ = capture_pcm.try_recover(e, true);
                }
            }
        }
        captured
    });

    let opens = Arc::new(AtomicU64::new(0));
    let player = Player::with_factory(
        Box::new(LoopbackFactory {
            device: playback_dev,
            opens: Arc::clone(&opens),
        }),
        PlayerConfig {
            fades_enabled: false,
            ..Default::default()
        },
    );
    player.play_queue(vec![t1.clone(), t2.clone()]);
    let ended = player.wait_for_state(PlayerState::Ended, Duration::from_secs(20));
    // Always release the capture thread, even when the assert below fails.
    stop_cap.store(true, Ordering::SeqCst);
    assert!(ended, "loopback playback failed: {:?}", player.last_error());
    assert_eq!(
        opens.load(Ordering::SeqCst),
        1,
        "gapless same-format tracks must not reopen the output"
    );
    std::thread::sleep(Duration::from_millis(200));
    player.shutdown();

    let captured = cap_handle.join().expect("capture thread");
    std::fs::remove_file(&t1).ok();
    std::fs::remove_file(&t2).ok();

    let offset = captured
        .windows(16)
        .position(|w| w == &expected[..16])
        .unwrap_or_else(|| {
            panic!(
                "could not align captured sine (len={}) with source; first 24 captured={:?}, expected={:?}",
                captured.len(),
                &captured[..captured.len().min(24)],
                &expected[..24]
            );
        });
    assert!(
        captured.len() >= offset + expected.len(),
        "captured {} samples after alignment, expected {}",
        captured.len().saturating_sub(offset),
        expected.len()
    );
    let window = &captured[offset..offset + expected.len()];
    if window != &expected[..] {
        let diff_idx = window
            .iter()
            .zip(expected.iter())
            .position(|(a, b)| a != b)
            .unwrap();
        let lo = diff_idx.saturating_sub(8);
        let hi = (diff_idx + 16).min(expected.len());
        panic!(
            "bit-perfect gapless mismatch at sample {diff_idx} (frame {}, offset={offset}, captured_len={}): captured[{}..{}]={:?}, expected={:?}",
            diff_idx / 2,
            captured.len(),
            lo,
            hi,
            &window[lo..hi],
            &expected[lo..hi]
        );
    }
}
