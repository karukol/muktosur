# Muktosur — agent quick reference

State: **v0.1.0-1 public release (`https://github.com/karukol/muktosur/releases/tag/v0.1.0`)**,
Phases 0–8 + review hardening (Batches 1–4) complete. `.deb`:
`target/debian/muktosur_0.1.0-1_amd64.deb` (gitignored); universal tarball:
`target/dist/muktosur-0.1.0-x86_64.tar.xz` (gitignored). History/evidence:
`PLAN.md`. User docs: `README.md`.

## Commands

```sh
export PATH="$HOME/.cargo/bin:$PATH"   # rustup 1.100 (MSRV 1.89); NEVER apt cargo (1.75 too old)
cargo test --workspace --all-features  # 107 unit tests (+5 ignored), clippy -D warnings clean
cargo run -p muktosur-app --features gui        # GUI app (default-run = "muktosur")
cargo deb -p muktosur-app --features gui        # rebuild .deb (release)
cargo build -p muktosur-audio --features alsa,pulse,opus,wavpack --bin player_cli
bash crates/app/packaging/build-tarball.sh      # universal x86_64 tarball (ubuntu:22.04 podman)
```

Bins: `probe_decode <file>` · `play_file <f> [--out raw:<p>|alsa:<dev>]` ·
`player_cli <files...> [--out alsa:<dev>|pulse:|null|raw:<p>] [--volume-db N] [--rg track|album]`
(stdin: `pause|resume|stop|seek N|play P|vol dB|pos|quit`).

Install on device: `pkexec dpkg -i /home/aurinko/Documents/Muktosur/target/debian/muktosur_0.1.0-1_amd64.deb`
(use absolute path — `pkexec` changes cwd; agent shell has no passwordless sudo). Deps are
already installed on Mint 22.3; plain `dpkg -i` suffices.

## Layout (key files)

| File | Role |
|---|---|
| `crates/core/src/lib.rs` | `StreamInfo` (+ReplayGain fields), `SampleFormat` candidates/`pack_i32` |
| `crates/core/src/dsp.rs` | gain/dither/`quantize_f64`, RG clamp, RBJ biquads, `ParametricEq`, `Crossfeed`, `parse_autoeq` |
| `crates/audio/src/engine.rs` | `Player`: controller+decode+output threads, epoch flush, DSP staging, `QueueItem{path,start,end}`, rubato `ResamplerWrapper` |
| `crates/audio/src/decode.rs` | `SymphoniaDecoder` streaming; MP4 trim (elst/iTunSMPB) + Opus preskip trim; ID3 parser + `lofty` metadata writer (`TagUpdate`, `write_metadata`), `read_metadata`, `read_cover_art`; local registry/probe registration (opus/wavpack) |
| `crates/audio/src/output.rs` | `Output`/`OutputFactory` traits, `NullOutput`, `FileOutput`, shared `DualOutputFactory` |
| `crates/audio/src/output_alsa.rs` | hw negotiation (exact→nearest rate+resample), ReserveDevice1 (zbus) |
| `crates/audio/src/output_pipewire.rs` | native PipeWire backend, own loop thread (`pw::keys` + `v0_3_49` gated via `pipewire-0_3_49`) |
| `crates/audio/src/output_pulse.rs` | shared-mode backend, own mainloop thread, bounded channel |
| `crates/audio/src/library.rs` | CUE (`INDEX 00` pregaps, multi-file) + M3U8 parsers/writer |
| `crates/app/src/gui.rs` | headerbar/menu/strip/ColumnView/tabs/status badges/settings+EQ+tag dialogs/covers |
| `crates/app/src/track_object.rs` | TrackObject GObject (`cue_start`/`cue_end`/`playing` props) |
| `crates/app/src/mpris.rs` | tokio thread; engine via `Weak<Player>`, `TrackBounds`, unbounded cmd channel, clean Drop |
| `crates/app/src/config.rs` | atomic TOML config, `.bak` backup on corrupt load, `sanitize()`, `#[serde(default)]` |
| `crates/app/packaging/` | desktop, metainfo, icons, changelog (cargo-deb config + distro variants in app Cargo.toml) |

Features: audio `alsa`(+zbus), `pulse`, `pipewire`(+`pipewire-0_3_49`), `opus`, `wavpack`;
app default = `gtk4-modern` (`gtk4/v4_14`, `pipewire-0_3_49`) + `pipewire`, base `gtk4` = `v4_6`.

## Invariants — do not break

- Canonical samples: interleaved **i32 left-justified**. Unity gain + no
  EQ/crossfeed + RG off = integer bit-perfect bypass (tests assert exact).
- DSP order: ReplayGain → EQ → crossfeed → volume → chunk limiter →
  TPDF dither at device bit depth. Fades only at discontinuities, never
  between gapless tracks (shared epoch = no fade).
- Epoch flush: controller bumps epoch → output waits for `producer_in_push`
  to clear, drains + acks → decode seeks/loads. `push_to_ring` uses a Dekker-style
  `SeqCst` `PushGuard` so no stale sample can leak past drain.
- Three timelines: `frames_timeline` (epoch, boundary markers),
  `source_timeline` (current file position; CUE end checks),
  reported position = `seek_base + played + epoch_adjust`
  (file-absolute; `process_boundaries` must seed from it, not raw sum).
- Same-format gapless: no epoch bump, no output reopen. Format change
  (rate/ch/bits; bits 0 = any) reopens via factory, old output first.
- Config playlist paths are maintained incrementally in `Config`
  (source of truth). **Never** collect paths from async-loaded stores
  at save time — loses not-yet-loaded tracks (fixed bug).
- ALSA reservation: queue name first (`ALLOW_REPLACEMENT`, no
  `DO_NOT_QUEUE`), side-thread `RequestRelease(200)`, poll
  `PrimaryOwner` (8 s). `pcm` field declared before `reservation`
  (drop order: device closes before name released).

## Gotchas (hard-won)

- Symphonia 0.6: `probe()` not `format()`; local `Probe`/`CodecRegistry`
  via `register_enabled_*`; tags at `rev.media.tags` (`tag.raw.key`,
  `RawValue`, `StandardTag::TrackTitle`); AAC/MP4 + Opus gapless = No
  (wrapper trims: MP4 elst/iTunSMPB, OpusHead preskip + granule dur).
- glib 0.21: `#[derive(glib::Properties)]` + `#[glib::derived_properties]`;
  timeout returns `glib::ControlFlow::Continue`; `Propagation::{Stop,Proceed}`.
- zbus 6: `connection::Builder::session().serve_at().build()`;
  `DO_NOT_QUEUE` name conflicts return **Err**, not `Ok(Exists)`.
- libpulse-binding: `standard::Mainloop::new() -> Option`,
  `Context::new(&ml, name)`, `Stream::new(&mut ctx, …)`, `write_copy`.
- WirePlumber can lose the analog sink after reservation cycles
  (default becomes `auto_null`, silent). Fix: `systemctl --user restart
  wireplumber` (mid-stream output errors now trigger one transparent
  reopen in `OutputSink`, or fallback to Pulse).
- GUI verification: launch on real `:0` (flashes window ~seconds), drive
  via `gdbus` MPRIS (Play/Pause/Seek/Quit), seed
  `~/.config/muktosur/config.toml` first, delete after. Test fixtures:
  regenerate with ffmpeg under `/tmp/opencode/muktosur-spikes/`.
- Engine timing tests use gated/recorded outputs — deterministic only
  via gates/flags; never assume first write = full chunk (partial
  frame-aligned flushes happen).

## TODO (post-0.1.0, priority order)

1. Flatpak packaging (hardware access caveats).
2. Refresh Podman container `.deb` builds (`ubuntu22`, `debian12`, `debian13`) when tagging next release.

## Always Ask Clarifying Questions Interactively

Whenever asking the user clarifying, design, scoping, or preference questions, always use the interactive multiple-choice question tool (`ask_question`) with concrete options instead of writing plain-text question lists.
