# Muktosur

A minimal, DeaDBeeF-style, playlist-first music player for Linux, built
around a clean bit-perfect signal path. Written in Rust + GTK4, decoding
with Symphonia (pure Rust) and outputting directly to ALSA hardware —
flat by default, tuned for headphone/IEM listening.

**Current release: 0.1.0-1** · Target: Linux Mint 22.3 / Ubuntu 24.04 (amd64)

![Muktosur main window](docs/screenshot-main.png)

## Features

- **Bit-perfect playback**: direct `hw:` ALSA output with format/rate
  negotiation, no plug-layer conversions, integer fast path when all
  processing is off.
- **Exclusive mode with grace**: ReserveDevice1 integration makes the
  sound server yield the card (and reclaim it on exit); if exclusive
  access is unavailable it falls back to a shared PulseAudio/PipeWire
  output automatically.
- **Gapless playback** with sample-accurate handling: MP3/FLAC/Ogg via
  decoder trim, AAC-in-M4A via own `elst`/`iTunSMPB` trimming, Opus
  pre-skip trimming. Same-format tracks never reopen the device.
- **Formats**: FLAC, WAV, MP3, Ogg Vorbis, Opus, M4A/AAC, ALAC,
  WavPack, AIFF (plus CUE sheets and M3U8 playlists).
- **DSP** (volume/RG/EQ/crossfeed off by default; click-suppression fades on): volume with TPDF dither, ReplayGain
  (track/album + preamp, peak-clamped), parametric EQ with AutoEq
  profile import, Bauer crossfeed, click-suppression fades, and a
  high-quality FFT resampler used only when the device can't run at
  the source rate. The status bar always shows the live signal path.
- **Playlist-first UI**: tabs of playlists, drag-and-drop files/folders,
  search filtering, header-click sorting, cover art (embedded or
  `cover.jpg`), double-click to play, Delete removes a row.
- **Integration**: MPRIS (media keys, desktop widgets), hardware media
  keys via the desktop session, TOML settings in `$XDG_CONFIG_HOME/muktosur/`.

## Installation

Download the latest release from [GitHub Releases](https://github.com/karukol/muktosur/releases):

- **Ubuntu 24.04 / Linux Mint 22.x / Debian 13 (amd64):**
  ```sh
  sudo apt install ./muktosur_0.1.0-1_amd64.deb
  ```
- **Universal x86_64 Linux tarball** (glibc ≥ 2.35, e.g. Ubuntu 22.04+, Fedora, Arch, openSUSE):
  ```sh
  tar -xf muktosur-0.1.0-x86_64.tar.xz
  ./muktosur-0.1.0-x86_64/run.sh
  ```

(or build it yourself, below). Then launch **Muktosur** from your
application menu or run `muktosur` in a terminal.

First use: open a folder (or drag files/folders onto the window),
double-click a track. The default output device is the system default
ALSA device (shared through PipeWire/Pulse). For bit-perfect exclusive
playback, open **Settings** and set the ALSA device to your DAC, e.g.
`hw:CARD=DAC,DEV=0`, with *Exclusive mode* on.

Shortcuts: `Space` play/pause · `Delete`/`BackSpace` remove track · `Ctrl+O` open files · `Ctrl+E` edit track tags.

## Building from source

```sh
# Rust (apt cargo 1.75 is too old — workspace deps need ≥ 1.89)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y

# Dev headers (needs sudo)
sudo apt install -y build-essential pkg-config libgtk-4-dev libasound2-dev libpulse-dev libpipewire-0.3-dev libclang-dev

cargo test --workspace --all-features
cargo run -p muktosur-app --features gui
```

Package a `.deb` (needs `cargo install cargo-deb --locked` once):

```sh
cargo deb -p muktosur-app --features gui
# → target/debian/muktosur_0.1.0-1_amd64.deb
```

## Troubleshooting

**Playing but no sound?** Check what the default sink is:
`pactl get-default-sink`. If it says `auto_null` while your real device
is missing from `pactl list sinks`, WirePlumber has lost the device
(rare; can happen after exclusive-mode handovers). Fix:
`systemctl --user restart wireplumber`, then restart Muktosur.

**Exclusive device busy?** The player falls back to shared output
automatically and logs why. Run `muktosur` from a terminal to see
playback/reservation messages.

## License

GPL-3.0-only. See `LICENSE` and `PLAN.md` for design notes and history.
