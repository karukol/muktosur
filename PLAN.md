# Muktosur — implementation plan (revised)

A minimal, DeaDBeeF-style, playlist-first music player for Linux.
Priority: a clean, bit-perfect signal path, flat by default, tuned for IEM listening.

## Status (2026-12-14)

**Phases 0–8 complete.** v0.1.0-1 installed on the target machine
(Mint 22.3); `.deb` at `target/debian/muktosur_0.1.0-1_amd64.deb`
(41 tests passing, clippy clean). For orientation in future sessions
read **`AGENTS.md`** first (state, commands, invariants, gotchas,
TODOs) — the rest of this file is the historical plan plus per-phase
evidence log. User-facing docs: `README.md`.

## Primary target (locked)

**Linux Mint 22.3 first** (Ubuntu 24.04 "Noble" base: glibc 2.39, GTK 4.14.5,
ALSA 1.2.11, PipeWire 1.0.5 + WirePlumber 0.4.17, libpulse via `pipewire-pulse`).
Build and test natively on Mint 22.3.

Later, in order:
1. Debian 13 / Ubuntu 24.04 — should run the same .deb (newer glibc/GTK).
2. Ubuntu 22.04 / Debian 12 — separate older-container build (glibc 2.35/2.36,
   GTK 4.6/4.8); use `FileChooserNative` so the port is mostly packaging.

## Settled decisions

| Area | Decision |
|---|---|
| Language | Rust (rustup stable; apt cargo 1.75 is too old for Symphonia 0.6, MSRV 1.85) |
| Audio engine | Pure Rust decode (Symphonia) + own DSP, direct ALSA `hw:` output primary |
| Shared mode | PulseAudio API backend (`libpulse-binding`), also works on PipeWire's Pulse server; labelled "not bit-perfect" |
| UI | GTK4 via gtk4-rs (feature `v4_14` for Mint), plain GTK, no libadwaita |
| Product shape | Playlist-first (tabs of playlists), no library database in v1 |
| Default sound | Flat. EQ/crossfeed/ReplayGain off by default |
| Licence | GPL-3.0-only (MPL-2.0 crates: symphonia, mpris-server, audio_thread_priority) |

## Amendments from plan review (load-bearing)

1. **AAC/M4A gapless needs own trimming.** Symphonia 0.6.1 reports ISO/MP4 and
   AAC-LC gapless = No (it parses `elst` and discards it; `iTunSMPB` unread).
   The decode wrapper must read `iTunSMPB` (Apple) or `elst` media_time
   (FFmpeg) at open and skip priming / drop padding frames itself.
2. **Gapless continuity includes bit depth.** Negotiate the widest device
   format (up to S32_LE) covering every track in the continuous segment;
   reopen only when a later track exceeds it. Never pack 24-bit into S16.
3. **No fades between gapless tracks** (a fade at a boundary *is* a gap).
   Fades only on pause/seek/stop/device-switch discontinuities.
4. **ReserveDevice1 spike gates Phase 0.** On PipeWire desktops, exclusive
   `hw:` depends on it. Spike with `pw-reserve -n Audio0 -r` first; the zbus
   implementation must serve `RequestRelease` (WirePlumber priority −20;
   request with higher, e.g. 0–100) and release the name on stop.
5. **Symphonia features explicit:** `default-features = false` + flac, mp3,
   vorbis, aac, alac, isomp4, wav, ogg, aiff. Defaults exclude MP3/AAC/MP4.

## Workspace (collapsed from 9 crates to 3)

```
crates/core/    SampleFormat, StreamInfo, i32 packing, DSP primitives, tags/playlist types
crates/audio/   Symphonia decoder wrapper, engine, ring buffer, outputs (alsa/pulse/file/null)
crates/app/     GTK4 UI, MPRIS, config
```

Canonical samples: interleaved **i32 left-justified** (16-bit << 16, 24-bit << 8).
Bit-perfect fast path packs integers straight to the negotiated device format.
DSP path runs in f64, dithers at the *device* bit depth during final packing.

## Phases

- **Phase 0 — Foundations & spikes** (current): workspace, rustup, dev headers;
  Spike A Symphonia decode + ALSA tone; Spike B ReserveDevice1 (`pw-reserve`);
  Spike C GTK4 ColumnView with 50k rows; Spike D AAC priming measurement.
- **Phase 1 — Bit-perfect CLI player:** decode thread, rtrb ring, ALSA output,
  format/rate negotiation, pause/seek, fades on discontinuities, file output.
- **Phase 2 — Gapless:** next-track prefetch, boundary markers, AAC trim.
- **Phase 3 — DSP:** volume+dither, ReplayGain, limiter, resampler fallback.
- **Phase 4 — GTK4 MVP (0.1 RC):** window, playlist tabs, ColumnView, status bar
  showing the real signal path, drag-and-drop, MPRIS, settings.
- **Phase 5 — Reservation & shared mode:** ReserveDevice1 via zbus, Pulse backend.
- **Phase 6 — Library features:** cover art, CUE, m3u8, sorting/filtering.
- **Phase 7 — EQ/crossfeed, Opus/WavPack** (feature-gated bindings).
- **Phase 8 — Packaging:** `.deb` (cargo-deb), desktop file, icons, metainfo;
  broaden to Debian 13 / Ubuntu 22.04 / Debian 12 builds here.

## Verification

- Bit-perfect: `snd-aloop` loopback capture vs source hash (`arecord`, trimmed).
- Check `/proc/asound/card*/pcm*p/sub0/hw_params` during playback.
- Gapless: split continuous sine across two files per format; loopback capture
  must show no inserted silence/discontinuity at the join (esp. M4A after trim).
- Golden-output tests through the file/null output backend.

## Phase 0 status on this machine (Mint 22.3)

Done (verified 2026-12-14):
- [x] rustup stable 1.100.1 installed user-locally; workspace scaffolds and
      `cargo test --workspace` passes (core packing tests + audio output test).
- [x] Symphonia 0.6.1 API integrated (`probe()`, `AudioDecoderOptions::gapless`).
- [x] **Spike D measured:** 48,000-frame fixtures decode frame-exact for WAV,
      FLAC, MP3, ALAC, Ogg Vorbis. AAC/M4A decodes 49,152 frames
      (= 48,000 + 1,024 priming + 128 padding) — own trim confirmed necessary.
- [x] **Canonical i32 verified:** 16-bit <<16 and 24-bit <<8 left-justified
      conversion confirmed against crafted WAV24 values (1000 → 256000,
      8388607 → 2147483392). `pcm` feature must be enabled explicitly.
- [x] `pw-reserve -n Audio0 -m` monitor: no holder reported (quiet).
- [x] Spike A (ALSA tone) and Spike C (GTK 50k columns): code compiles with
      `--features alsa` / `--features gui` (dev headers installed); awaiting
      interactive run by user (window scroll test / 1 s tone, may hit
      "device busy" while PipeWire holds the HDA card — see Spike B).
- [ ] Spike B (reserve/release): test with `pw-reserve -n Audio0 -r` while
      watching desktop audio drop/return; then implement via zbus.

User-run (needs sudo password):
```
sudo apt install -y build-essential pkg-config libgtk-4-dev libasound2-dev libpulse-dev
sudo modprobe snd-aloop    # later, for the bit-perfect test
```
Then: `cargo run -p muktosur-audio --features alsa --bin spike_alsa_tone`
and `cargo run -p muktosur-app --features gui --bin spike_gtk_columns`.

### Spike A/B results (2026-12-14, this machine)

- Spike A: direct `hw:CARD=PCH,DEV=0` tone played 48,000 frames at
  negotiated 48 kHz/S16_LE when WirePlumber had suspended the idle sink.
- Spike B: while PipeWire was playing, direct open failed EBUSY as expected.
  `pw-reserve -n Audio0 -r -p 100` made WirePlumber release the card
  (playback rerouted to `auto_null`), after which the ALSA tone played
  exclusively. On release the analog sink returns (renamed `.2`).
  Implication: exclusive mode must acquire the reservation before opening
  `hw:` and release it on stop; idle-suspend makes it *usually* unnecessary
  but never guaranteed.
- Spike C: compiles; interactive 50k-row scroll run still=user's terminal.

### Phase 1 first slice (2026-12-14)

- `SymphoniaDecoder` streaming API (`next_chunk` → interleaved i32),
  `probe_decode` refactored onto it.
- Engine: decode thread → `rtrb` per-sample ring → output thread,
  `play_stream` to any `Output` (null/file verified; ALSA next).
- CLI `play_file`: WAV→raw-i32 sample-exact vs Python reference;
  FLAC output byte-identical to WAV; MP3/OGG frame-exact 48,000;
  M4A still 49,152 (priming trim = Phase 2 work, Spike D).
- ALSA backend (`output_alsa`, `--features alsa`): negotiation per §3.3
  (native depth → wider, exact rate required, readback verified), typed
  `writei` paths per format, bounded xrun recovery, drain on drop.
  Verified on Mint HDA: 16-bit → S16_LE; 24-bit → S32_LE (HDA rejects
  S24_3/S24_LE); busy device → clean error naming the reservation fix.
  Lesson logged: `writei` returns frames, not elements — byte-offset
  accounting against it livelocks at the tail.
- Transport engine (`Player`): controller + decode + output threads,
  pause/resume/seek/stop via epoch flush handshake (output drains stale
  audio + acks; producer aborts its chunk the moment the epoch moves, so
  no stale samples land after the ack). Pause holds buffered audio
  (no discarding), position from atomics, `current_info()` from Loaded.
  Verified by gated-output integration tests (seek lands sample-exact,
  pause freezes the recorded stream) and scripted `player_cli` runs.
- Fades (default on, `PlayerConfig`): 5 ms linear fade-in after
  play/resume/seek, fade-out tails on pause and on epoch transitions.
  Never between tracks (gapless shares one epoch).
- Not yet: ALSA device enumeration for the settings UI, in-process
  ReserveDevice1 (Phase 5; `pw-reserve` works externally today), fades
  are not yet applied to the `play_stream` slice path.

### Phase 2: gapless + queue (2026-12-14)

- Queue in the controller (`play_queue`, Next/Prev), auto-advance on
  decoder EOF via `LoadGapless` (no epoch bump): same-format tracks
  continue into the same ring on the same output (verified: factory
  opened once, recording byte-contiguous across the boundary).
  Boundary markers flip `current_index` in the output thread as the
  played position crosses them.
- Format changes (rate/channels/bits) reopen the output via
  `OutputFactory` (old output drained/dropped first); fixed outputs
  error clearly instead. True 5 s-ahead prefetch not needed yet: the
  EOF open hides inside the 1.4 s ring cushion.
- AAC-in-MP4 trim in the decoder wrapper: own MP4 box walker reads
  `elst` (segment/media timescales) and `iTunSMPB` (preferred);
  priming skipped, padding dropped, seek targets mapped into the raw
  timeline. Verified on ffmpeg AAC: 49,152 → 48,000 frames, split-sine
  files join phase-continuous (boundary error 0.0012 FS).
- `player_cli` plays queues (multiple file args), prints index.
- Not yet: loopback (`snd-aloop`) gapless capture test (needs sudo
  modprobe), skip-on-error for corrupt queue entries.

### Phase 3: DSP (2026-12-14)

- Core `dsp` module: dB↔gain, ReplayGain clamp-to-peak, TPDF-dithered
  quantization to the device bit depth with whole-chunk peak limiter,
  RBJ peaking biquad (Phase 7 builds EQ on it). Unit-tested.
- Output-thread gain staging: slew-limited software volume (60 dB per
  50 ms) × smoothed ReplayGain, applied only when non-unity — the
  all-off path stays on the integer bit-perfect bypass. ReplayGain
  tags read from container metadata at decode open.
- Resampler: rubato FFT streaming converter in the decode thread
  (delay-skip + silence-flush to exact frame count), engaged when the
  negotiated output rate differs from the source. ALSA negotiation
  gained a nearest-rate fallback pass that reports the actual rate.
- Verified: volume −6.02 dB → ratio 0.5000 (≤1 LSB16 err); tagged
  FLAC ReplayGain −6 dB → 0.5012 (≤1.5 LSB16); 44.1→48 kHz resample
  frame-exact with phase-accurate samples.
- Not yet: EQ/crossfeed (Phase 7), ALSA mixer volume alternative,
  look-ahead limiter (chunk limiter for now).

### Phase 4: GTK MVP (2026-12-14)

- Window with playlist tabs (add via "+" notebook action, close via
  tab button), each tab a `ColumnView` (Title/Artist/Album/Duration)
  over a `TrackObject` ListStore with search-as-you-type filtering.
- Transport (play/pause toggle, stop, prev/next), seek scale with
  drag detection, volume scale (−40…+12 dB, live), double-click to
  play, Delete removes row, Space/Ctrl+O shortcuts, drag-and-drop of
  files/folders, Open/Open Folder file dialogs (recursive folder scan
  for audio extensions). Metadata loads on background threads.
- Status bar shows the live signal path (device, rate/bits/channels,
  bit-perfect vs resampled vs DSP verdict) plus position/duration.
- Settings dialog: ALSA device string, exclusive flag (stored; wired
  in Phase 5), fades, ReplayGain mode/preamp, volume. Device/fades
  changes apply on restart (noted in UI); volume/RG apply live.
- Persistence: TOML config in XDG config dir (volume, RG, device,
  playlists by path, active tab, window size). Paths are maintained
  incrementally in config — collecting them from async-loaded stores
  at save time loses tracks (bug found & fixed).
- MPRIS via mpris-server on its own tokio thread: Play/Pause/Seek/
  SetPosition/Next/Previous/Volume/Quit, metadata + status + position
  sync from the UI tick. The startup queue is preloaded (paused) so
  media keys work from cold start.
- Verified: 29 workspace tests; live run driven entirely over D-Bus
  (Play→Playing, metadata q30/length/url, Position tracking, Pause,
  Quit exits) with config surviving restarts.
- Not yet: interactive drag-and-drop/dialog testing by hand, cover
  art (Phase 6), output-device switching without restart.

### Phase 5: reservation + shared mode (2026-12-14)

- ReserveDevice1 in-process (zbus): queue for
  `org.freedesktop.ReserveDevice1.Audio<N>` with ALLOW_REPLACEMENT,
  RequestRelease(200) to the holder on a side thread, poll for
  ownership (8 s deadline). Served interface answers RequestRelease
  for higher priorities. The reservation is held for the whole ALSA
  session and dropped after the PCM (name released on close).
  Verified live on Mint/WirePlumber: playing app takes the card
  (paplay rerouted to auto_null, ALSA RUNNING owned by the app);
  on exit the analog sink is reclaimed by WirePlumber. Acquisition
  latency varies (usually <1 s when the server holds the device;
  can time out when idle/suspended — playback then proceeds on the
  freed device or falls back, see below).
- Pulse shared-mode backend (`output_pulse`): dedicated thread owns
  the standard mainloop/context/stream; bounded channel backpressure
  from the engine output thread; ~200 ms server buffer cap; drain on
  close. Reports the source rate (server resamples internally), so
  the engine resampler stays off; `is_bit_perfect()` is false.
- Fallback selection (`DualFactory` in GUI/CLI): exclusive `hw:` →
  ALSA (with reservation); on failure → shared Pulse with a log line.
  Non-exclusive or device `pulse` → Pulse directly. Status bar now
  distinguishes bit-perfect / resampled / shared / DSP from the
  actual output path.
- Verified: reservation takeover (above), direct Pulse playback
  alongside a paplay holder, EBUSY→Pulse fallback, GUI+MPRIS
  exclusive playback owned by the app process.
- Not yet: handling a higher-priority RequestRelease mid-playback
  (flagged, acted on at next reopen), native PipeWire backend.

### Phase 6: library features (2026-12-14)

- Cover art: embedded picture extraction in the decoder
  (`read_cover_art`), folder `cover/folder/front.{jpg,png,webp}`
  fallback, loaded per current track on a background thread into the
  toolbar Picture (generation-guarded). Verified with an
  ffmpeg-generated tagged FLAC (ignored-by-default test).
- CUE: parser in `library::cue` (FILE/TRACK/TITLE/PERFORMER/INDEX 01,
  quoted names, album vs track tags). The GUI loader expands cue
  files into virtual tracks (audio file + start/end sample bounds,
  deduped against a standalone copy of the audio file in the same
  batch). Engine queue items gained `start`/`end`: load seeks to the
  start, production stops exactly at the end (source-timeline
  counter; a separate epoch timeline drives boundary markers, with
  the reported position rebased per track). Verified live: 3-track
  cue album advanced Opening→Middle→Finale gaplessly over MPRIS
  with relative position/duration correct.
- M3U8: parser (relative paths, `file://` URLs with percent-decoding,
  EXTINF titles) in `library::m3u8`, loader expansion with EXTINF
  title fallback, and GUI export to .m3u8 (FileDialog save).
  Verified live via MPRIS metadata (EXTINF title + resolved path).
- Sorting: ColumnView header sorting via per-column custom sorters
  over a SortListModel in the model chain (store → sort → filter).
  Filtering (search-as-you-type) from Phase 4 retained.
- Not yet: interactive drag-and-drop/header-click testing by hand,
  tag editing, multi-file CUE pregap (INDEX 00) handling.

### Phase 7: EQ, crossfeed, Opus/WavPack (2026-12-14)

- Parametric EQ in the engine DSP path (after ReplayGain, before
  crossfeed/volume): per-channel biquad sets (peaking/low-shelf/
  high-shelf/low-pass/high-pass, RBJ coefficients in core `dsp`),
  rebuilt live on config/rate change. With EQ or crossfeed active
  the chunk path converts to f64, applies RG → EQ → crossfeed →
  volume ramp → chunk limiter → TPDF dither quantize; unity gains
  with no filters still take the integer bit-perfect bypass.
- Crossfeed: Bauer-style one-pole design (700 Hz, feed presets
  −12/−6/−3 dB), stereo only.
- Settings UI: EQ preset dropdown (Flat/Bass/Vocal/Treble/Custom),
  AutoEq profile import (PK/HS/LS/LP/HP parser in core), crossfeed
  dropdown; bands + crossfeed persist in config and apply live.
- Opus via sister crate `symphonia-opus` (pure Rust) and WavPack via
  `symphonia-codec-wavpack`, registered at Fallback tier in a local
  CodecRegistry/Probe (feature-gated `opus`/`wavpack`, enabled in
  the app). Opus preskip/end trimming handled in our wrapper via
  the MP4 trim machinery (OpusHead pre-skip + granule duration).
- Verified: EQ +6 dB @1 kHz doubles steady-state RMS; crossfeed
  creates the expected fed opposite channel; WavPack decodes
  bit-identical to WAV; Opus decodes frame-exact (48,000) with
  correlation 0.99997 to the source after trim.
- Not yet: per-band GUI editing (presets + import only), measured
  AutoEq target curves beyond parametric import.

### Phase 8: packaging (2026-12-14)

- `cargo deb` configuration in crates/app/Cargo.toml: package
  `muktosur` 0.1.0-1 amd64 (2.0 MB), section sound, explicit Depends
  (libc6 >= 2.39, libgtk-4-1 >= 4.14, libglib2.0-0t64, libasound2t64,
  libpulse0, libgcc-s1) matching the Mint 22.3 / Ubuntu 24.04 floor.
- Assets: /usr/bin/muktosur, desktop file
  (io.github.muktosur.Muktosur.desktop, audio MIME types), hicolor
  icons (SVG + generated 48/256 PNGs), AppStream metainfo,
  changelog.Debian.gz, GPL-3 copyright.
- Verified: dpkg-deb contents/control inspection;
  desktop-file-validate clean; appstreamcli validates except the
  homepage-URL warning (no project URL exists yet — none fabricated);
  install into a clean rootfs via dpkg --root (unpack + configure,
  deps expectedly absent there); the installed binary launches and
  plays via MPRIS (Playing + metadata) on this Mint 22.3 machine.
- Broadening (Debian 13 / Ubuntu 22.04 / Debian 12 builds) and a
  Flatpak remain future work; the .deb targets Ubuntu 24.04 /
  Mint 22.x as decided.

### Post-0.1.0 polish (2026-12-14)

- App icon: vinyl-record design (SVG master in
  `packaging/icons/muktosur.svg`, supersampled PNGs 48–512) replacing
  the placeholder play-button glyph; package rebuilt + reinstalled.
- UI refresh (still plain GTK, no libadwaita): `GtkHeaderBar` with
  centered symbolic transport (accent suggested-action play/pause),
  search + settings on the right; now-playing strip (cover art,
  title/artist labels, seek, time, volume, export); CSS layer
  (teal accent, rounded controls/sliders/tabs, muted status bar).
  Verified by live screenshot + MPRIS playback on the installed
  binary. 41 tests, clippy clean.
- Icon-only header actions (`document-open`/`folder-open`/
  `preferences-system`/`document-save` + volume glyph, labels as
  tooltips); window controls kept as native distinct circles.
- Bugfix: first double-click on a playlist row did nothing — the
  100 ms tick force-reselected the playing row whenever the user's
  selection differed, swallowing row activation between the two
  clicks. Selection now follows the engine track only on change.
- Bugfix: MP3 tags were entirely missing (Symphonia 0.6.1's MP3
  demuxer emits no metadata revisions, so Album/Artist/RG/APIC were
  empty). Added a self-contained ID3v2 (2.2/2.3/2.4) + ID3v1 parser
  in `decode.rs` feeding `read_metadata`, `read_cover_art`, and the
  `StreamInfo` ReplayGain merge; 4 new unit tests.
- Follow-scroll guard: `select_current_row` no longer selects or
  scrolls when the target row is already the user's selection
  (double-click play), so the view is never yanked after a click.
- UI polish round 2: accent-tinted selected rows, flat tab-close
  buttons, tabular-nums time/duration (duration right-aligned),
  ellipsized row labels, now-playing/status separators, pill
  scrollbars. 45 tests, clippy clean.

### Review fixes, `snd-aloop` capture & mid-playback `RequestRelease` (2026-12-14)

- Engine & DSP hardening (`engine.rs`, `dsp.rs`, `lib.rs`): fixed gapless
  format-change drain synchronization, deferred boundary metadata/ReplayGain
  until crossing the frame marker, kept resampler target rates and CUE/gapless
  timelines aligned on source frames, added `last_error` surfacing, output
  write-error auto-reopen/recovery (`reset_output` on failure so Restart
  recovers cleanly), and Nyquist frequency clamping in RBJ `Biquad` filters.
- GUI, desktop & MPRIS (`gui.rs`, `mpris.rs`): implemented `HANDLES_OPEN` /
  `connect_open` for passing paths from file managers/CLI, matched playing rows
  by `TrackObject` identity across live sorting/filtering, preserved active
  `playing_playlist_id` across tab reorder/close, hot-swapped `Player` on
  Settings apply, synced `ColumnView` sort order with engine playback queue,
  deduped CUE entries against audio files, fixed MPRIS URI percent-encoding,
  CUE-aware seek clamping, and clean quit.
- Metadata, decoders & library (`decode.rs`, `library.rs`): added UTF-8 safe
  `percent_decode`, bounded ID3v2 parsing (32 MiB cap + v2.4 unsynchronization
  / data-length-indicator flags), and fast metadata-only `read_metadata` with
  MP4/Opus trimmed durations.
- Reservation, Pulse & mid-playback `RequestRelease` (`output.rs`,
  `output_alsa.rs`, `output_pulse.rs`, `engine.rs`, `gui.rs`, `player_cli.rs`):
  reused `DeviceReservation` across format changes, replaced Pulse buffer vector
  reallocations with bounded recycling, added `Output::is_released` + immediate
  `pcm.drop()` on released `AlsaOutput`, fast-fail `AcquireError::Refused` when
  `RequestRelease(200)` returns `false`, shared `DualOutputFactory`, and
  transparent mid-playback / while-paused release & resume fallback in `Player`.
- Added `crates/audio/tests/aloop_gapless.rs` (`snd_aloop_bit_perfect_gapless_capture`,
  `#[ignore]`, verified bit-identical across 96,000 frames over `snd-aloop`).
- Verified: 58 default workspace tests + 2 ignored tests (`cover_art_from_flac_with_attached_picture`,
  `snd_aloop_bit_perfect_gapless_capture`) pass, `clippy --all-targets -D warnings` clean,
  and `.deb` rebuilt (`target/debian/muktosur_0.1.0-1_amd64.deb`).

### Queue skip-on-error, PipeWire, EQ/AutoEq, Tag editor, multi-distro & UI polish (2026-12-14)

- Engine & backends (`engine.rs`, `output.rs`, `output_pipewire.rs`): skip-on-error
  advances gaplessly past unplayable queued tracks (`max_consecutive` guard); added native
  PipeWire backend (`pipewire` / `pipewire:<node>`, optional `pipewire-0_3_49` requested-frames
  hint, bounded ring/channel).
- DSP, AutoEq & CUE (`dsp.rs`, `library.rs`, `decode.rs`): added per-band EQ GUI editor
  (`EqBand` presets + add/remove/freq/Q/gain/kind rows), measured AutoEq GraphicEQ & target-curve
  parser/fitter (`parse_autoeq` / `parse_target_curve`), multi-file CUE pregap (`INDEX 00`) handling,
  and non-destructive metadata tag editing UI + `lofty` tag writer preserving FLAC ReplayGain and
  cover art (`write_metadata`, `Ctrl+E`).
- Cross-distro packaging & GTK 4.6 compatibility (`crates/app/Cargo.toml`, `gui.rs`,
  `io.github.muktosur.Muktosur.metainfo.xml`): added homepage/VCS/bugtracker AppStream URLs
  (`appstreamcli validate --no-net` passes), split `gtk4-modern` (`v4_14`) vs `v4_6` (`FileChooserNative`,
  `set_selected`, `set_keep_aspect_ratio`, `load_from_data`), added `[package.metadata.deb.variants]`
  for `ubuntu22`, `debian12`, and `debian13` (verified via Podman `dpkg -i` + `ldd` prior to final UI pass).
- Minimal UI polish (`gui.rs`, `track_object.rs`): flat borderless headerbar icon buttons, centered
  circular teal play/pause hero button, `⋯` action menu + right-click row `PopoverMenu`, fixed
  `52x52` cover placeholder frame, unified `#14b8a6` seek/volume scales + clickable mute/0.0 dB
  badge, `TrackObject::playing` `#`/icon column + active-title highlight, flattened `ColumnView` headers,
  hidden single-tab `×` close button, empty-playlist drop overlay, split semantic status badge +
  tabular telemetry footer, and card-grouped Settings/Tag/Rename dialogs.
- Verified: 70 default workspace tests (18 core, 45 audio, 7 app) + 5 ignored audio/PipeWire/`snd-aloop`
  tests pass, `clippy --workspace --all-targets -D warnings` clean in both `v4_6` and `v4_14` modes,
  live `DISPLAY=:0` GUI verified via isolated D-Bus/MPRIS + screenshots, host `.deb` rebuilt and installed.

### Post-review hardening (2026-12-15)

Independent review of the three commits above found 2 blockers and a
reopen-correctness cluster; all fixed here:

- **Mute crash (blocker)**: `toggle_mute` called `set_value` under a live
  `borrow_mut`, synchronously re-entering the volume handler's
  `borrow_mut` (panic/abort). Handler now `try_borrow_mut`s and bails;
  `toggle_mute` / Settings Apply apply volume themselves via `apply_volume`.
- **Atomic tag writes (blocker)**: `write_metadata` now edits a temp copy
  in the same directory, fsyncs, and renames over the original (no more
  truncate-in-place data-loss window); applies to *all* tag sets (no
  resurrection from RIFF INFO/APE/ID3v1), sanitizes input, skips no-op
  writes. Tag editor writes on a worker thread (result via the loader
  channel), refuses CUE-segment edits and editing the playing file, and
  forces MPRIS metadata resend after editing the playing track.
- **Reopen correctness**: ALSA/PipeWire report frames actually written on
  error, so `flush_chunk` retries only the unwritten tail; rate/channel
  change on reopen drops the tail (≤1 chunk) instead of stopping playback;
  `output_ready` gates decode during reopen (resampler no longer dropped);
  fade-tail/write errors no longer poison `shared.error` when a factory
  can reopen; `open_fresh` never re-arms fade-in; fixed outputs are
  retained on format change instead of dropped. `current_info` is now
  epoch-tagged so stale info can't drive a reopen (seek re-tags).
- **Skip-on-error**: paused failures load the next track paused (no
  autoplay); resampler-flush `Failed` no longer also emits `Ended`
  (double-skip). PipeWire: open timeout detaches instead of unbounded
  join, `Drain` no longer discards queued audio, unsupported channel
  layouts fail over to Pulse, thread exit marks the stream dead.
- **DSP/CUE**: AutoEq fit returns no bands for out-of-range curves and
  sorts/filters input; NaN values rejected in parametric profiles;
  unrecognized multi-column curve headers error instead of using the raw
  response; `magnitude_db` guards non-finite/tiny rates. CUE: carried
  pregap tracks survive renumbering, per-FILE TITLE/PERFORMER kept,
  pregap>start invalidated, checked time arithmetic.
- **GUI/MPRIS/packaging**: EQ editor previews live (Cancel restores),
  sanitizes + caps bands at 64; Clear Playlist asks first; MPRIS
  `SetPosition` validates track-id and clamps to segment length, `Play`
  no longer toggles, external `SetVolume` syncs back to the GUI slider;
  default features now include `gui`; summary/badge tick caching.
- **Tests**: +9 (79 passed, 5 ignored): partial-write tail retry,
  rate-change reopen continues, secondary-tag clearing, failed-write
  atomicity, AutoEq narrow-range/unsorted/NaN/header cases;
  PipeWire silent test now asserts real consumption; `snd-aloop` test
  skips gracefully without the module and counts factory opens.
- Deferred minors: ALSA `RequestRelease` helper thread has no timeout
  (acquire path is bounded at 8 s); removing one CUE/M3U8 segment row
  doesn't persist (config granularity is per-file); GTK 4.6
  `select_current_row` scroll fallback unverified on real 4.6.

### Phase 1: playback modes & up-next queue (2026-12-15)

- Engine: `RepeatMode {Off, All, One}` + shuffle as Shared atomics with
  `Player` setters/getters; controller keeps a playback *order*
  permutation (identity, or Fisher-Yates with current track anchored
  first) separate from queue order. Natural advance, skip-on-error,
  Next/Prev all traverse the order. Repeat-One restarts via in-place
  epoch-bump + seek (no reopen). Repeat-All wraps (reshuffles on wrap).
  Up-next queue (`queue_next(idx)`, FIFO): pops before order traversal,
  keeps the interrupted resume point, and consumes the order step when
  the queued track is also next-in-order (no double-play). Queue loads
  and Stop clear the diversion; `Prev` clears it.
- GUI: shuffle/repeat icon toggles in the now-playing strip (repeat
  cycles Off→All→One with distinct icon), synced from engine state each
  tick (MPRIS clients can drive them too); row context menu gains
  "Play Next" (queues when the row's playlist is playing, else starts
  that playlist there); status footer shows active modes.
- MPRIS: `LoopStatus` ↔ repeat and `Shuffle` read/write wired both ways.
- Tests: +6 (85 passed, 5 ignored): order permutation properties,
  compute_advance up-next/resume semantics, repeat-one restart
  signatures, repeat-all wrap sequence, shuffle full-permutation
  playback, gated up-next interrupt/resume with long tracks.

### Phase 2: library browser (scan-on-demand) (2026-12-15)

- Config gains `library_roots`; Settings → Music Library lists roots
  with add/remove folder (modern FileDialog / FileChooserNative).
- A pinned **Library** tab (sentinel id, placeholder config entry at
  index 0 whose paths are never persisted) is created/synced from
  roots. Scan-on-demand: collect files under roots (deduped across
  overlapping roots), load through the existing progressive loader,
  sorted Artist → Album → Title by default. Rescan via the header
  menu or clearing the tab; rescanning stops library playback first.
  No index/cache file and no network, per the approved roadmap.
- Tests: +2 (87 passed, 5 ignored): library_roots config round-trip,
  root-overlap dedupe over a temp tree. Deferred, as before: removing
  individual library/CUE rows does not persist (per-file granularity).

### Phase 2b: library tree view (2026-12-15)

- The Library tab now renders an Artist -> Album -> Track tree
  (`TreeListModel` + `TreeExpander` columns) instead of a flat list;
  headers toggle expansion on double-click, search auto-expands and
  keeps matching ancestors visible. Tracks keep identity with the flat
  queue list, so playback/queue/MPRIS paths are unchanged.
- Tree APIs are GTK 4.10+, so the tree is gated to `gtk4-modern`; the
  base 4.6 build keeps the flat sorted library (same queue semantics).
- New `LibraryNode` GObject + grouping builder with unit tests
  (89 passed, 5 ignored).

### Universal tarball bundle (2026-12-15)

- `crates/app/packaging/build-tarball.sh` builds the app in an Ubuntu
  22.04 container (glibc 2.35 floor; flat GTK 4.6 library, no native
  PipeWire backend — bundled PulseAudio reaches PipeWire via
  pipewire-pulse) and assembles `muktosur-<version>-x86_64.tar.xz`
  (~13 MB) with every non-libc library bundled (collected in-container;
  host-side copying silently misses version-skewed libs), gdk-pixbuf
  loaders, GIO modules, desktop file, icons, and a `run.sh` launcher.
- Verified: `ldd` fully resolves inside a pristine ubuntu:22.04
  container, and the binary launches there up to GTK display init.
  Output lands in `target/dist/` (git-excluded, built on demand).
- Bundle refinement: libraries are collected inside the build container
  (host-side copying silently missed version-skewed libs); the glib
  stack is intentionally not bundled (host glib >= 2.72 on any GTK 4
  desktop; avoids host dlopen module mismatches), verified resolving
  in a pristine jammy container with only host glib added.

### Code review hardening & public v0.1.0 release (2026-12-19)

- Completed a full read-only audit of all crates, CLI bins, tests, Cargo
  manifests, packaging scripts, README, and vendored `zbus` handshake patch,
  then fixed all Critical/High (excluding Flatpak) and key Medium/Low items
  across four batches (`b6fa79d`):
  - **Outputs & ReserveDevice1:** fixed PulseAudio `S24Le` → `S24_32le` mapping,
    frame-aligned `write_copy`, bounded stall/shutdown, and persistent write
    error cap; fixed ALSA `RequestNameReply::AlreadyOwner` takeover and
    fast-fail D-Bus errors; clamped PipeWire `sample_rate` and rejected
    sub-frame writes; replaced `player_cli` dual arg parsers with single-pass
    validation.
  - **Core DSP, decoder & library:** rejected non-finite ReplayGain tags/gains;
    converted `SymphoniaDecoder::seek` targets via `frames_to_ts` (`i128`);
    hardened MP4 64-bit box bounds, `b"soun"` track selection (with `hdlr`-less
    fallback), strict `----`/`name`/`data` `iTunSMPB` parsing, and AAC-only
    trimming; split ID3 `TXXX` raw bytes for UTF-16 BOM safety and fixed v2.4
    per-frame unsync; hardened `write_metadata` temp files; stripped UTF-8 BOMs
    and fixed header latching/aliases/`file://localhost/`/newlines/trailing
    `INDEX 00`; replaced tautological limiter test with proportionality check.
  - **Engine:** added `producer_in_push` Dekker handshake closing the
    `push_to_ring` epoch TOCTOU; fixed `OutputSink` silent stall recovery paths
    via `reopen_failed`; cleared `decode_eof` before `format_drain` and added
    `consumer.is_empty()` to EOF check; re-checked `epoch` after `LoadGapless`
    I/O; tracked `eq_seen_channels`; routed fade-out tails through active DSP;
    capped `RepeatMode::All` failures; switched `RepeatMode::One` to gapless
    `LoadGapless`; reloaded audible track on seek during preload; clamped
    `NaN`/`+inf` volume dB; unpinned shuffle wrap; slept when paused on full
    ring; clamped `decode_frames` for >16 channels.
  - **GUI, MPRIS, config & packaging:** bound/unbound Library `TreeExpander`
    in `connect_bind`/`connect_unbind`; fixed `open_external_paths`, GTK 4.6
    Library D&D, `gtk4-modern` tag editor & async close/mismatch handling,
    `sync_library_tab` startup index lookup, `LoadMsg::Done` generation +
    cancel flag, symlink cycle guard, `EqEditor`/`ListItem` weak refs,
    multi-file D&D, `summary_cache`, `hot_swap_player` repeat/shuffle,
    Library `select_current_row`, cover clearing, and search broadcast;
    upgraded `mpris.rs` (`TrackBounds`, `Seeked`/position sync, initial/echoed
    volume, `DesktopEntry`, `i128`, unbounded channel, 2 s init timeout, clean
    `Drop` join); made `config.rs` atomic with `.bak` backup and `sanitize()`;
    fixed `pipewire?/v0_3_49` weak dep, raised MSRV to `1.89`, added
    `default-run = "muktosur"`, hardened `build-tarball.sh` (removed host-ABI
    GIO modules, relocatable `loaders.cache.in`), updated `muktosur.desktop`
    MIME types and `README.md`.
- Verification: `cargo test --workspace --all-features` (**107 passed, 0 failed,
  5 ignored**), `cargo clippy --workspace --all-targets --all-features -- -D warnings`
  clean, GTK 4.6 and `gui,gtk4-modern` (no `pipewire`) checks clean, isolated
  `dbus-run-session` live MPRIS GUI smoke test passed.
- Release (`293461e`, tag `v0.1.0`): added `.gitignore`, untracked build
  `.deb`s, made `karukol/muktosur` **public**, rebuilt both release artifacts
  (`muktosur_0.1.0-1_amd64.deb` and `muktosur-0.1.0-x86_64.tar.xz`), and
  published `https://github.com/karukol/muktosur/releases/tag/v0.1.0`.
