//! GTK4 interface (Phase 4 MVP): playlist tabs, transport, seek/volume,
//! signal-path status bar, drag-and-drop, settings, MPRIS sync.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

#[cfg(feature = "gtk4-modern")]
use crate::library_node::{build_library_roots, LibraryNode, KIND_ALBUM, KIND_ARTIST, KIND_TRACK};
use gtk4::glib::{self, Propagation};
use gtk4::prelude::*;
use gtk4::{
    Adjustment, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, ColumnView,
    ColumnViewColumn, CustomFilter, CustomSorter, DropDown, Entry, EventControllerKey, FileFilter,
    FilterChange, FilterListModel, GestureClick, Image, Label, MenuButton, Notebook, Orientation,
    Overflow, Overlay, PolicyType, PopoverMenu, Scale, ScrolledWindow, SearchEntry,
    SignalListItemFactory, SingleSelection, SizeGroup, SizeGroupMode, SortListModel, SpinButton,
    StringList, ToggleButton, Window,
};
#[cfg(feature = "gtk4-modern")]
use gtk4::{FileDialog, ListScrollFlags};
use muktosur_audio::decode::{read_metadata, write_metadata, TagUpdate};
use muktosur_audio::engine::{Player, PlayerConfig, PlayerState, RepeatMode};
use muktosur_audio::output::DualOutputFactory;
use muktosur_core::dsp::{CrossfeedConfig, EqBand, EqBandKind, ReplayGainMode};
use muktosur_core::StreamInfo;

use crate::config::{Config, PlaylistData};
use crate::mpris::MprisHandle;
use crate::track_object::{format_time, TrackData, TrackObject};

const CSS: &str = r#"
@define-color accent #14b8a6;
@define-color accent_bg_color #14b8a6;
@define-color accent_color #14b8a6;

headerbar {
    border-bottom: 1px solid alpha(currentColor, 0.08);
    padding-top: 2px;
    padding-bottom: 2px;
}
button {
    border-radius: 9px;
    padding: 5px 10px;
}
button.flat {
    background: transparent;
    border-color: transparent;
    box-shadow: none;
    padding: 5px 7px;
}
button.flat:hover {
    background: alpha(currentColor, 0.08);
}
button.flat:active {
    background: alpha(currentColor, 0.14);
}
button.circular {
    border-radius: 999px;
    padding: 0;
    min-width: 32px;
    min-height: 32px;
}
button.play-hero {
    min-width: 36px;
    min-height: 36px;
    border-radius: 999px;
    padding: 0;
    background: @accent;
    color: #ffffff;
    border: none;
    box-shadow: 0 1px 3px alpha(#000000, 0.22);
}
button.play-hero:hover {
    background: shade(@accent, 0.92);
}
button.play-hero:active {
    background: shade(@accent, 0.84);
}
button.stop-subtle {
    opacity: 0.65;
    min-width: 28px;
    min-height: 28px;
}
button.stop-subtle:hover {
    opacity: 1.0;
}
button.suggested-action {
    background: @accent;
    color: #ffffff;
    border: none;
    border-radius: 9px;
    padding: 6px 14px;
}
button.suggested-action:hover {
    background: shade(@accent, 0.9);
}
/* Window controls keep native compact circles so the minimize /
   maximize / restore glyphs stay visually distinct. */
windowcontrols button {
    padding: 0;
    min-width: 28px;
    min-height: 28px;
    border-radius: 999px;
}
entry, searchentry {
    border-radius: 9px;
}
entry > image.left, searchentry > image.left {
    margin-right: 6px;
}

.nowplaying-strip {
    padding: 6px 4px 10px 4px;
}
.nowplaying-cover-frame {
    border-radius: 10px;
    background: alpha(currentColor, 0.06);
    border: 1px solid alpha(currentColor, 0.08);
}
.nowplaying-cover {
    border-radius: 9px;
}
.nowplaying-title {
    font-weight: 700;
    font-size: 1.03em;
}
.nowplaying-artist {
    opacity: 0.65;
    font-size: 0.88em;
}
.time-label {
    font-variant-numeric: tabular-nums;
}
.vol-badge {
    font-size: 0.82em;
    min-width: 54px;
    padding: 2px 6px;
    border-radius: 6px;
}

scale trough {
    border-radius: 999px;
    min-height: 4px;
    background: alpha(currentColor, 0.14);
    border: none;
}
scale highlight {
    border-radius: 999px;
    min-height: 4px;
    background: @accent;
}
scale slider {
    min-width: 11px;
    min-height: 11px;
    margin: -4px;
    border-radius: 999px;
    background: @accent;
    border: none;
    box-shadow: 0 0 0 1px alpha(#000000, 0.16);
}
scale:hover slider {
    min-width: 13px;
    min-height: 13px;
    margin: -5px;
}

notebook {
    border: none;
    background: transparent;
}
notebook > stack {
    border: none;
    background: transparent;
}
notebook > header {
    border: none;
    border-bottom: 1px solid alpha(currentColor, 0.08);
    background: transparent;
    padding: 0 2px;
}
notebook > header tab {
    border: none;
    border-image: none;
    background-image: none;
    outline: none;
    box-shadow: none;
    border-radius: 8px 8px 0 0;
    padding: 5px 10px;
    margin: 2px 2px 0 2px;
    background: transparent;
}
notebook > header tab:hover {
    background: alpha(currentColor, 0.05);
}
notebook > header tab:checked {
    border: none;
    border-image: none;
    background-image: none;
    background: alpha(currentColor, 0.08);
    box-shadow: inset 0 -2px 0 @accent;
    font-weight: 600;
}
/* Tab close buttons: flat ghosts instead of boxed mini-buttons. */
notebook > header tab button {
    background: transparent;
    border: none;
    box-shadow: none;
    padding: 0 4px;
    min-width: 16px;
    min-height: 16px;
    border-radius: 999px;
    opacity: 0.65;
}
notebook > header tab button:hover {
    background: alpha(currentColor, 0.14);
    opacity: 1.0;
}

columnview {
    background: transparent;
}
columnview > header {
    background: transparent;
    border: none;
    border-bottom: 1px solid alpha(currentColor, 0.08);
    box-shadow: none;
}
columnview > header > button {
    font-weight: 600;
    font-size: 0.86em;
    opacity: 0.72;
    background: transparent;
    background-image: none;
    border: none;
    border-image: none;
    box-shadow: none;
    border-radius: 0;
    padding: 6px 8px;
}
columnview > header > button:hover {
    background: alpha(currentColor, 0.05);
    opacity: 0.95;
}
columnview > listview > row {
    border-radius: 6px;
    margin: 1px 2px;
}
columnview row:hover {
    background: alpha(currentColor, 0.05);
}
columnview row:selected {
    background: alpha(@accent, 0.16);
}
columnview row:selected:focus {
    background: alpha(@accent, 0.22);
}
.playing-icon {
    color: @accent;
}
.playing-title {
    color: @accent;
    font-weight: 700;
}
.tree-artist {
    font-weight: 700;
}
.tree-album {
    font-weight: 600;
    opacity: 0.85;
}

.empty-state-title {
    font-weight: 700;
    font-size: 1.08em;
}
.empty-state-sub {
    opacity: 0.68;
    font-size: 0.9em;
}

.statusbar {
    border-top: 1px solid alpha(currentColor, 0.08);
    padding-top: 6px;
    font-size: 0.85em;
}
.status-pill {
    font-size: 0.82em;
    font-weight: 700;
    letter-spacing: 0.03em;
    border-radius: 999px;
    padding: 2px 8px;
}
.badge-bitperfect {
    background: alpha(@accent, 0.16);
    color: @accent;
}
.badge-dsp {
    background: alpha(currentColor, 0.10);
    color: currentColor;
}
.badge-warn {
    background: alpha(#f59e0b, 0.18);
    color: #f59e0b;
}
.badge-err {
    background: alpha(#ef4444, 0.18);
    color: #ef4444;
}
.badge-idle {
    background: alpha(currentColor, 0.08);
    opacity: 0.78;
}

.section-title {
    font-weight: 700;
    font-size: 0.92em;
    opacity: 0.78;
}
.settings-card {
    border-radius: 12px;
    background: alpha(currentColor, 0.035);
    border: 1px solid alpha(currentColor, 0.08);
    padding: 12px;
}

/* Slim pill scrollbars. */
scrollbar slider {
    border-radius: 999px;
    min-width: 8px;
    min-height: 8px;
}
togglebutton:checked {
    background: alpha(@accent, 0.28);
}
button.toggle-on {
    background: alpha(@accent, 0.28);
}
"#;

fn make_player(config: &Config) -> ArcPlayer {
    let mode = match config.rg_mode.as_str() {
        "track" => ReplayGainMode::Track,
        "album" => ReplayGainMode::Album,
        _ => ReplayGainMode::Off,
    };
    let pc = PlayerConfig {
        fades_enabled: config.fades_enabled,
        volume_db: config.volume_db,
        replaygain_mode: mode,
        replaygain_preamp_db: config.rg_preamp_db,
        eq_bands: config.eq_bands.clone(),
        crossfeed: config.crossfeed,
        ..Default::default()
    };
    std::sync::Arc::new(Player::with_factory(
        Box::new(DualOutputFactory::new(
            config.output_device.clone(),
            config.exclusive,
        )),
        pc,
    ))
}

type ArcPlayer = std::sync::Arc<Player>;

enum LoadMsg {
    Track {
        playlist_id: u64,
        generation: u64,
        data: TrackData,
    },
    Done {
        playlist_id: u64,
        generation: u64,
    },
    Cover {
        generation: u64,
        data: Option<Vec<u8>>,
    },
    /// Result of a background tag write (`write_metadata` on a worker
    /// thread; lofty rewrites can take seconds on large files).
    TagWritten {
        path: String,
        saved: Option<TagUpdate>,
        error: Option<String>,
    },
}

/// Sentinel playlist id for the pinned Library tab (never assigned by
/// `next_playlist_id`, which counts up from 0).
const LIBRARY_PLAYLIST_ID: u64 = u64::MAX;

struct Playlist {
    id: u64,
    page: Overlay,
    /// Tree model over `store` (Library tab only; `None` for playlists).
    tree_model: Option<gtk4::TreeListModel>,
    store: gtk4::gio::ListStore,
    filter: CustomFilter,
    sort_model: SortListModel,
    filter_model: FilterListModel,
    selection: SingleSelection,
    #[cfg_attr(not(feature = "gtk4-modern"), allow(dead_code))]
    view: ColumnView,
    tab_label: Label,
    close_btn: Button,
    row_popover: PopoverMenu,
    generation: u64,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusBadgeKind {
    BitPerfect,
    DspActive,
    Warning,
    Error,
    Idle,
}

impl StatusBadgeKind {
    fn css_class(self) -> &'static str {
        match self {
            Self::BitPerfect => "badge-bitperfect",
            Self::DspActive => "badge-dsp",
            Self::Warning => "badge-warn",
            Self::Error => "badge-err",
            Self::Idle => "badge-idle",
        }
    }
}

struct App {
    window: ApplicationWindow,
    notebook: Notebook,
    playlists: Vec<Playlist>,
    player: Option<ArcPlayer>,
    player_ref: std::sync::Arc<std::sync::Mutex<std::sync::Weak<Player>>>,
    playing_playlist_id: Option<u64>,
    playing_track: Option<TrackObject>,
    pending_autoplay: Option<(u64, u64, String)>,
    config: Config,
    play_btn: Button,
    seek_adj: Adjustment,
    volume_adj: Adjustment,
    vol_btn: Button,
    vol_db_btn: Button,
    pre_mute_volume_db: Option<f64>,
    status_badge: Label,
    status_state_label: Label,
    status_format_label: Label,
    elapsed_label: Label,
    duration_label: Label,
    np_title_label: Label,
    np_artist_label: Label,
    search_query: Rc<RefCell<String>>,
    load_tx: std::sync::mpsc::Sender<LoadMsg>,
    load_rx: std::sync::mpsc::Receiver<LoadMsg>,
    mpris: Option<MprisHandle>,
    user_seeking: bool,
    applying_volume: bool,
    dirty: bool,
    last_save: Instant,
    last_index: Option<usize>,
    mpris_index: Option<usize>,
    mpris_repeat: RepeatMode,
    mpris_shuffle: bool,
    shuffle_btn: ToggleButton,
    repeat_btn: Button,
    last_state: PlayerState,
    next_playlist_id: u64,
    cover_pic: gtk4::Picture,
    cover_gen: u64,
    startup_cued: bool,
    tag_editor: Option<TagEditorWidgets>,
    /// `(playlist id, generation, item count) -> summary`: item durations never
    /// mutate in place, so `(id, generation, count)` invalidates on switches,
    /// rescans, and reloads.
    summary_cache: Option<(u64, u64, u32, String)>,
    /// Flat track list backing the Library tab (sorted artist/album/title).
    lib_tracks: Vec<TrackObject>,
    lib_autoexpand: bool,
    last_badge_kind: Option<StatusBadgeKind>,
}

/// Live widgets of the modal tag editor, kept so the tick can report the
/// asynchronous write result back into the dialog.
struct TagEditorWidgets {
    path: String,
    window: Window,
    status: Label,
    save_btn: Button,
    entries: Vec<Entry>,
}

fn is_audio_path(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "flac"
                | "wav"
                | "wave"
                | "mp3"
                | "ogg"
                | "oga"
                | "opus"
                | "m4a"
                | "m4b"
                | "aac"
                | "aif"
                | "aiff"
                | "wv"
                | "cue"
                | "m3u"
                | "m3u8"
        ),
        None => false,
    }
}

fn collect_audio_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if root.is_file() {
        if is_audio_path(root) {
            out.push(root.to_path_buf());
        }
    } else if root.is_dir() {
        let mut visited = std::collections::HashSet::new();
        if let Ok(canon) = std::fs::canonicalize(root) {
            visited.insert(canon);
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                paths.sort();
                for p in paths {
                    if p.is_dir() {
                        // Guard against symlink cycles (e.g. `self -> .`).
                        if let Ok(canon) = std::fs::canonicalize(&p) {
                            if visited.insert(canon) {
                                stack.push(p);
                            }
                        }
                    } else if is_audio_path(&p) {
                        out.push(p);
                    }
                }
            }
        }
        out.sort();
    }
    out
}

/// All audio files under the library roots, deduplicated (by canonical path
/// when available) and sorted (overlapping roots/symlinks must not double-list).
fn collect_library_paths(roots: &[String]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        for p in collect_audio_files(Path::new(root)) {
            let key = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if seen.insert(key) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn rebuild_roots_box(roots_box: &GtkBox, roots_local: &Rc<RefCell<Vec<String>>>) {
    while let Some(child) = roots_box.first_child() {
        roots_box.remove(&child);
    }
    let roots = roots_local.borrow().clone();
    if roots.is_empty() {
        let label = Label::new(Some(
            "No library folders. Add a folder to browse your collection in the Library tab.",
        ));
        label.set_xalign(0.0);
        label.set_wrap(true);
        label.add_css_class("dim-label");
        roots_box.append(&label);
        return;
    }
    for (i, root) in roots.iter().enumerate() {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        let label = Label::new(Some(root));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        row.append(&label);
        let remove_btn = Button::with_label("\u{00d7}");
        remove_btn.add_css_class("flat");
        remove_btn.set_tooltip_text(Some("Remove folder"));
        let rb = roots_box.clone();
        let rl = roots_local.clone();
        remove_btn.connect_clicked(move |_| {
            rl.borrow_mut().remove(i);
            rebuild_roots_box(&rb, &rl);
        });
        row.append(&remove_btn);
        roots_box.append(&row);
    }
}

fn dedupe_strings(items: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let t = item.trim();
        if !t.is_empty() && seen.insert(t.to_string()) {
            out.push(t.to_string());
        }
    }
    out
}

fn track_data_from(meta: muktosur_audio::decode::TrackMetadata, path: &Path) -> TrackData {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    TrackData {
        path: path.to_string_lossy().into_owned(),
        title: meta.title.clone().filter(|t| !t.is_empty()).unwrap_or(stem),
        artist: meta.artist.clone().unwrap_or_default(),
        album: meta.album.clone().unwrap_or_default(),
        duration_frames: meta.duration_frames.unwrap_or(0),
        sample_rate: meta.info.sample_rate,
        cue_start: None,
        cue_end: None,
    }
}

fn send_track(
    tx: &std::sync::mpsc::Sender<LoadMsg>,
    playlist_id: u64,
    generation: u64,
    data: TrackData,
) {
    let _ = tx.send(LoadMsg::Track {
        playlist_id,
        generation,
        data,
    });
}

/// Load one audio file's metadata into a TrackData (with an optional
/// title hint from an m3u8 EXTINF), or a filename placeholder when the
/// file cannot be probed (so the playlist still lists it).
fn send_metadata_track(
    tx: &std::sync::mpsc::Sender<LoadMsg>,
    playlist_id: u64,
    generation: u64,
    path: &Path,
    title_hint: Option<String>,
) {
    match read_metadata(path) {
        Ok(meta) => {
            let mut data = track_data_from(meta, path);
            if data.title
                == path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            {
                if let Some(h) = title_hint {
                    if !h.is_empty() {
                        data.title = h;
                    }
                }
            }
            send_track(tx, playlist_id, generation, data);
        }
        Err(_) => {
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            send_track(
                tx,
                playlist_id,
                generation,
                TrackData {
                    path: path.to_string_lossy().into_owned(),
                    title: title_hint.filter(|t| !t.is_empty()).unwrap_or(stem),
                    artist: String::new(),
                    album: String::new(),
                    duration_frames: 0,
                    sample_rate: 48_000,
                    cue_start: None,
                    cue_end: None,
                },
            );
        }
    }
}

/// Expand one CUE file entry into virtual tracks on the loader thread.
fn expand_cue_file(
    tx: &std::sync::mpsc::Sender<LoadMsg>,
    playlist_id: u64,
    generation: u64,
    sheet: &muktosur_audio::library::cue::CueSheet,
    cue_file: &muktosur_audio::library::cue::CueFile,
    audio_path: &Path,
) {
    let (rate, file_duration, meta_title, meta_artist, meta_album) = match read_metadata(audio_path)
    {
        Ok(m) => (
            m.info.sample_rate.max(1),
            m.duration_frames.unwrap_or(0),
            m.title,
            m.artist,
            m.album,
        ),
        Err(_) => (48_000, 0, None, None, None),
    };
    let to_samples = |cd_frames: u64| -> u64 { (cd_frames * rate as u64) / 75 };
    for (i, track) in cue_file.tracks.iter().enumerate() {
        let start = to_samples(track.start_cd_frames);
        let mut end = if let Some(next) = cue_file.tracks.get(i + 1) {
            to_samples(next.pregap_cd_frames.unwrap_or(next.start_cd_frames))
        } else {
            cue_file
                .trailing_pregap_cd_frames
                .map(&to_samples)
                .unwrap_or(file_duration)
        };
        if end <= start {
            end = file_duration;
        }
        let stem = audio_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        send_track(
            tx,
            playlist_id,
            generation,
            TrackData {
                path: audio_path.to_string_lossy().into_owned(),
                title: track
                    .title
                    .clone()
                    .filter(|t| !t.is_empty())
                    .or_else(|| meta_title.clone())
                    .unwrap_or(stem),
                artist: track
                    .artist
                    .clone()
                    .or_else(|| cue_file.artist.clone())
                    .or_else(|| sheet.album_artist.clone())
                    .or_else(|| meta_artist.clone())
                    .unwrap_or_default(),
                album: cue_file
                    .title
                    .clone()
                    .or_else(|| sheet.album_title.clone())
                    .or_else(|| meta_album.clone())
                    .unwrap_or_default(),
                duration_frames: end.saturating_sub(start),
                sample_rate: rate,
                cue_start: Some(start),
                cue_end: Some(end),
            },
        );
    }
}

fn load_cover_bytes(path: &Path) -> Option<Vec<u8>> {
    if let Ok(Some(art)) = muktosur_audio::decode::read_cover_art(path) {
        return Some(art.data);
    }
    let dir = path.parent()?;
    for name in ["cover", "folder", "front"] {
        for ext in ["jpg", "jpeg", "png", "webp"] {
            let p = dir.join(format!("{name}.{ext}"));
            if let Ok(bytes) = std::fs::read(&p) {
                return Some(bytes);
            }
        }
    }
    None
}

fn column_sorter(property: &'static str) -> CustomSorter {
    CustomSorter::new(move |a, b| {
        let (Some(aa), Some(bb)) = (
            a.downcast_ref::<TrackObject>(),
            b.downcast_ref::<TrackObject>(),
        ) else {
            return gtk4::Ordering::Equal;
        };
        let ord = if property == "duration-text" {
            aa.duration_frames().cmp(&bb.duration_frames())
        } else {
            aa.property::<String>(property)
                .cmp(&bb.property::<String>(property))
        };
        match ord {
            std::cmp::Ordering::Less => gtk4::Ordering::Smaller,
            std::cmp::Ordering::Greater => gtk4::Ordering::Larger,
            std::cmp::Ordering::Equal => gtk4::Ordering::Equal,
        }
    })
}

fn bind_row_right_click(
    widget: &impl IsA<gtk4::Widget>,
    item: &gtk4::ListItem,
    selection: &SingleSelection,
    cell_hit: &Rc<Cell<bool>>,
) {
    let click = GestureClick::builder().button(3).build();
    let item_w = item.downgrade();
    let sel_c = selection.clone();
    let hit_c = cell_hit.clone();
    click.connect_pressed(move |_, _, _, _| {
        let Some(item_c) = item_w.upgrade() else {
            return;
        };
        let pos = item_c.position();
        if pos != gtk4::INVALID_LIST_POSITION {
            sel_c.select_item(pos, true);
            hit_c.set(true);
        }
    });
    widget.add_controller(click);
}

fn index_factory(selection: SingleSelection, cell_hit: Rc<Cell<bool>>) -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    let active_sigs: Rc<RefCell<HashMap<gtk4::ListItem, (TrackObject, glib::SignalHandlerId)>>> =
        Rc::new(RefCell::new(HashMap::new()));

    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let bx = GtkBox::new(Orientation::Horizontal, 0);
        bx.set_hexpand(true);
        bx.set_vexpand(true);
        bx.set_margin_top(3);
        bx.set_margin_bottom(3);
        bx.set_margin_start(4);
        bx.set_margin_end(4);

        let num = Label::new(None);
        num.set_hexpand(true);
        num.set_xalign(0.0);
        num.add_css_class("dim-label");
        num.add_css_class("time-label");

        let icon = Image::from_icon_name("media-playback-start-symbolic");
        icon.set_hexpand(true);
        icon.set_halign(gtk4::Align::Start);
        icon.set_pixel_size(14);
        icon.add_css_class("playing-icon");
        icon.set_visible(false);

        bx.append(&num);
        bx.append(&icon);

        let num_w = num.downgrade();
        item.connect_position_notify(move |li| {
            let pos = li.position();
            if pos != gtk4::INVALID_LIST_POSITION {
                if let Some(num_pos) = num_w.upgrade() {
                    num_pos.set_text(&(pos + 1).to_string());
                }
            }
        });
        bind_row_right_click(&bx, item, &selection, &cell_hit);
        item.set_child(Some(&bx));
    });

    let sigs_bind = active_sigs.clone();
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let Some(bx) = item.child().and_downcast::<GtkBox>() else {
            return;
        };
        let Some(num) = bx.first_child().and_downcast::<Label>() else {
            return;
        };
        let Some(icon) = num.next_sibling().and_downcast::<Image>() else {
            return;
        };
        let pos = item.position();
        if pos != gtk4::INVALID_LIST_POSITION {
            num.set_text(&(pos + 1).to_string());
        }
        if let Some((old_obj, sig)) = sigs_bind.borrow_mut().remove(item) {
            old_obj.disconnect(sig);
        }
        if let Some(obj) = item.item().and_downcast::<TrackObject>() {
            let sync = {
                let num = num.clone();
                let icon = icon.clone();
                move |playing: bool| {
                    num.set_visible(!playing);
                    icon.set_visible(playing);
                }
            };
            sync(obj.playing());
            let sig = obj.connect_playing_notify(move |o| {
                sync(o.playing());
            });
            sigs_bind.borrow_mut().insert(item.clone(), (obj, sig));
        }
    });

    factory.connect_unbind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        if let Some((old_obj, sig)) = active_sigs.borrow_mut().remove(item) {
            old_obj.disconnect(sig);
        }
    });

    factory
}

fn label_factory(
    property: &'static str,
    selection: SingleSelection,
    cell_hit: Rc<Cell<bool>>,
    dim: bool,
) -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    let active_sigs: Rc<RefCell<HashMap<gtk4::ListItem, (TrackObject, glib::SignalHandlerId)>>> =
        Rc::new(RefCell::new(HashMap::new()));
    let highlight_playing = property == "title";

    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let label = Label::new(None);
        label.set_hexpand(true);
        label.set_vexpand(true);
        label.set_margin_top(3);
        label.set_margin_bottom(3);
        label.set_margin_start(4);
        label.set_margin_end(4);
        if property == "duration-text" {
            label.set_xalign(1.0);
            label.add_css_class("time-label");
        } else {
            label.set_xalign(0.0);
        }
        if dim {
            label.add_css_class("dim-label");
        }
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        bind_row_right_click(&label, item, &selection, &cell_hit);
        item.set_child(Some(&label));
    });

    let sigs_bind = active_sigs.clone();
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let Some(label) = item.child().and_downcast::<Label>() else {
            return;
        };
        if let Some((old_obj, sig)) = sigs_bind.borrow_mut().remove(item) {
            old_obj.disconnect(sig);
        }
        if let Some(obj) = item.item().and_downcast::<TrackObject>() {
            label.set_text(&obj.property::<String>(property));
            if highlight_playing {
                let apply_cls = {
                    let lbl = label.clone();
                    move |playing: bool| {
                        if playing {
                            lbl.add_css_class("playing-title");
                        } else {
                            lbl.remove_css_class("playing-title");
                        }
                    }
                };
                apply_cls(obj.playing());
                let sig = obj.connect_playing_notify(move |o| {
                    apply_cls(o.playing());
                });
                sigs_bind.borrow_mut().insert(item.clone(), (obj, sig));
            }
        }
    });

    factory.connect_unbind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        if let Some((old_obj, sig)) = active_sigs.borrow_mut().remove(item) {
            old_obj.disconnect(sig);
        }
    });

    factory
}

#[cfg(feature = "gtk4-modern")]
fn library_node_of(item: &gtk4::ListItem) -> Option<LibraryNode> {
    let row = item.item()?.downcast::<gtk4::TreeListRow>().ok()?;
    row.item()?.downcast::<LibraryNode>().ok()
}

#[cfg(feature = "gtk4-modern")]
fn library_expander_factory(
    selection: SingleSelection,
    cell_hit: Rc<Cell<bool>>,
) -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    let active_sigs: Rc<RefCell<HashMap<gtk4::ListItem, (TrackObject, glib::SignalHandlerId)>>> =
        Rc::new(RefCell::new(HashMap::new()));

    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let bx = GtkBox::new(Orientation::Horizontal, 0);
        bx.set_hexpand(true);
        bx.set_vexpand(true);
        bx.set_margin_top(3);
        bx.set_margin_bottom(3);
        bx.set_margin_start(4);
        bx.set_margin_end(4);
        let expander = gtk4::TreeExpander::new();
        let icon = Image::from_icon_name("media-playback-start-symbolic");
        icon.set_pixel_size(14);
        icon.add_css_class("playing-icon");
        icon.set_visible(false);
        bx.append(&expander);
        bx.append(&icon);
        bind_row_right_click(&bx, item, &selection, &cell_hit);
        item.set_child(Some(&bx));
    });

    let sigs_bind = active_sigs.clone();
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let Some(bx) = item.child().and_downcast::<GtkBox>() else {
            return;
        };
        if let Some(expander) = bx.first_child().and_downcast::<gtk4::TreeExpander>() {
            let row = item.item().and_downcast::<gtk4::TreeListRow>();
            expander.set_list_row(row.as_ref());
        }
        let Some(icon) = bx.last_child().and_downcast::<Image>() else {
            return;
        };
        if let Some((old_obj, sig)) = sigs_bind.borrow_mut().remove(item) {
            old_obj.disconnect(sig);
        }
        icon.set_visible(false);
        if let Some(node) = library_node_of(item) {
            if let Some(track) = node.track() {
                let icon_c = icon.clone();
                let sync = move |playing: bool| icon_c.set_visible(playing);
                sync(track.playing());
                let sig = track.connect_playing_notify(move |o| sync(o.playing()));
                sigs_bind.borrow_mut().insert(item.clone(), (track, sig));
            }
        }
    });

    factory.connect_unbind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        if let Some(bx) = item.child().and_downcast::<GtkBox>() {
            if let Some(expander) = bx.first_child().and_downcast::<gtk4::TreeExpander>() {
                expander.set_list_row(None::<&gtk4::TreeListRow>);
            }
        }
        if let Some((old_obj, sig)) = active_sigs.borrow_mut().remove(item) {
            old_obj.disconnect(sig);
        }
    });

    factory
}

#[cfg(feature = "gtk4-modern")]
fn library_label_factory(
    property: &'static str,
    selection: SingleSelection,
    cell_hit: Rc<Cell<bool>>,
    dim: bool,
) -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    let active_sigs: Rc<RefCell<HashMap<gtk4::ListItem, (TrackObject, glib::SignalHandlerId)>>> =
        Rc::new(RefCell::new(HashMap::new()));

    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let label = Label::new(None);
        label.set_hexpand(true);
        label.set_vexpand(true);
        label.set_margin_top(3);
        label.set_margin_bottom(3);
        label.set_margin_start(4);
        label.set_margin_end(4);
        if property == "duration-text" {
            label.set_xalign(1.0);
            label.add_css_class("time-label");
        } else {
            label.set_xalign(0.0);
        }
        if dim {
            label.add_css_class("dim-label");
        }
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        bind_row_right_click(&label, item, &selection, &cell_hit);
        item.set_child(Some(&label));
    });

    let sigs_bind = active_sigs.clone();
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let Some(label) = item.child().and_downcast::<Label>() else {
            return;
        };
        if let Some((old_obj, sig)) = sigs_bind.borrow_mut().remove(item) {
            old_obj.disconnect(sig);
        }
        for cls in ["tree-artist", "tree-album", "playing-title"] {
            if label.has_css_class(cls) {
                label.remove_css_class(cls);
            }
        }
        let Some(node) = library_node_of(item) else {
            label.set_text("");
            return;
        };
        match (property, node.kind()) {
            ("title", KIND_ARTIST) => {
                label.set_text(&node.label());
                label.add_css_class("tree-artist");
            }
            ("title", KIND_ALBUM) => {
                label.set_text(&node.label());
                label.add_css_class("tree-album");
            }
            ("title", KIND_TRACK) => {
                if let Some(track) = node.track() {
                    label.set_text(&track.title());
                    let apply_cls = {
                        let lbl = label.clone();
                        move |playing: bool| {
                            if playing {
                                lbl.add_css_class("playing-title");
                            } else if lbl.has_css_class("playing-title") {
                                lbl.remove_css_class("playing-title");
                            }
                        }
                    };
                    apply_cls(track.playing());
                    let sig = track.connect_playing_notify(move |o| apply_cls(o.playing()));
                    sigs_bind.borrow_mut().insert(item.clone(), (track, sig));
                }
            }
            ("artist", KIND_TRACK) => {
                if let Some(track) = node.track() {
                    label.set_text(&track.artist());
                }
            }
            ("album", KIND_TRACK) => {
                if let Some(track) = node.track() {
                    label.set_text(&track.album());
                }
            }
            ("duration-text", KIND_TRACK) => {
                if let Some(track) = node.track() {
                    label.set_text(&track.property::<String>("duration-text"));
                }
            }
            _ => label.set_text(""),
        }
    });

    factory.connect_unbind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        if let Some((old_obj, sig)) = active_sigs.borrow_mut().remove(item) {
            old_obj.disconnect(sig);
        }
    });

    factory
}

fn build_row_context_menu() -> gtk4::gio::Menu {
    let menu = gtk4::gio::Menu::new();
    let sec1 = gtk4::gio::Menu::new();
    sec1.append(Some("Play"), Some("win.play-selected"));
    sec1.append(Some("Play Next"), Some("win.queue-next"));
    sec1.append(Some("Edit Track Tags…"), Some("win.edit-tags"));
    sec1.append(Some("Remove from Playlist"), Some("win.remove-selected"));
    menu.append_section(None, &sec1);
    let sec2 = gtk4::gio::Menu::new();
    sec2.append(Some("Export Playlist (M3U8)…"), Some("win.export-playlist"));
    menu.append_section(None, &sec2);
    menu
}

impl App {
    fn active_idx(&self) -> usize {
        let page = self.notebook.current_page().unwrap_or(0) as usize;
        page.min(self.playlists.len().saturating_sub(1))
    }

    fn playlist_index_by_id(&self, id: u64) -> Option<usize> {
        self.playlists.iter().position(|p| p.id == id)
    }

    fn sync_tab_close_buttons(&self) {
        let show = self.playlists.len() > 1;
        for pl in &self.playlists {
            pl.close_btn
                .set_visible(show && pl.id != LIBRARY_PLAYLIST_ID);
        }
    }

    fn set_playing_track(&mut self, next: Option<TrackObject>, active: bool) {
        if self.playing_track.as_ref() != next.as_ref() {
            if let Some(old) = self.playing_track.take() {
                old.set_playing(false);
            }
            self.playing_track = next;
        }
        if let Some(t) = &self.playing_track {
            if t.playing() != active {
                t.set_playing(active);
            }
        }
    }

    fn add_playlist(&mut self, rc: &Rc<RefCell<App>>, name: String) -> usize {
        let id = self.next_playlist_id;
        self.next_playlist_id += 1;
        self.add_playlist_with_id(rc, name, id)
    }

    fn add_playlist_with_id(&mut self, rc: &Rc<RefCell<App>>, name: String, id: u64) -> usize {
        let store = gtk4::gio::ListStore::new::<TrackObject>();
        let query_rc = self.search_query.clone();
        let filter = CustomFilter::new(move |obj| {
            let q = query_rc.borrow();
            if q.is_empty() {
                return true;
            }
            let q = q.to_lowercase();
            let Some(t) = obj.downcast_ref::<TrackObject>() else {
                return true;
            };
            t.title().to_lowercase().contains(&q)
                || t.artist().to_lowercase().contains(&q)
                || t.album().to_lowercase().contains(&q)
        });
        let sort_model = SortListModel::new(Some(store.clone()), None::<CustomSorter>);
        let filter_model = FilterListModel::new(Some(sort_model.clone()), Some(filter.clone()));
        let selection = SingleSelection::new(Some(filter_model.clone()));
        let view = ColumnView::new(Some(selection.clone()));
        let cell_hit = Rc::new(Cell::new(false));

        let idx_col = ColumnViewColumn::new(
            Some("#"),
            Some(index_factory(selection.clone(), cell_hit.clone())),
        );
        idx_col.set_fixed_width(38);
        idx_col.set_resizable(false);
        view.append_column(&idx_col);

        for (title, prop, dim, fixed_w) in [
            ("Title", "title", false, None),
            ("Artist", "artist", true, None),
            ("Album", "album", true, None),
            ("Duration", "duration-text", true, Some(74)),
        ] {
            let col = ColumnViewColumn::new(
                Some(title),
                Some(label_factory(
                    prop,
                    selection.clone(),
                    cell_hit.clone(),
                    dim,
                )),
            );
            if let Some(w) = fixed_w {
                col.set_fixed_width(w);
                col.set_resizable(false);
            } else {
                col.set_expand(true);
                col.set_resizable(true);
            }
            col.set_sorter(Some(&column_sorter(prop)));
            view.append_column(&col);
        }
        sort_model.set_sorter(view.sorter().as_ref());
        if let Some(sorter) = view.sorter() {
            let rc_sort = rc.clone();
            sorter.connect_changed(move |_, _| {
                if let Ok(mut app) = rc_sort.try_borrow_mut() {
                    app.on_playlist_resorted(id);
                }
            });
        }

        let row_popover = PopoverMenu::from_model(Some(&build_row_context_menu()));
        row_popover.set_parent(&view);
        row_popover.set_has_arrow(false);
        {
            let right_click = GestureClick::builder().button(3).build();
            let popover_c = row_popover.clone();
            let fm_c = filter_model.clone();
            let hit_c = cell_hit.clone();
            right_click.connect_pressed(move |_, _, x, y| {
                let was_cell = hit_c.replace(false);
                if was_cell && fm_c.n_items() > 0 {
                    popover_c.set_pointing_to(Some(&gtk4::gdk::Rectangle::new(
                        x as i32, y as i32, 1, 1,
                    )));
                    popover_c.popup();
                }
            });
            view.add_controller(right_click);
        }

        let scrolled = ScrolledWindow::builder()
            .child(&view)
            .hexpand(true)
            .vexpand(true)
            .build();

        let empty_box = GtkBox::new(Orientation::Vertical, 8);
        empty_box.set_halign(gtk4::Align::Center);
        empty_box.set_valign(gtk4::Align::Center);
        empty_box.set_can_target(false);
        let empty_icon = Image::from_icon_name("folder-music-symbolic");
        empty_icon.set_pixel_size(40);
        empty_icon.add_css_class("dim-label");
        let empty_title = Label::new(Some("No tracks in playlist"));
        empty_title.add_css_class("empty-state-title");
        let empty_sub = Label::new(Some(
            "Drop audio files, folders, or CUE / M3U8 sheets — or press Ctrl+O",
        ));
        empty_sub.add_css_class("empty-state-sub");
        empty_box.append(&empty_icon);
        empty_box.append(&empty_title);
        empty_box.append(&empty_sub);

        let sync_empty = {
            let empty_box = empty_box.clone();
            let empty_title = empty_title.clone();
            let empty_sub = empty_sub.clone();
            let store = store.clone();
            let fm = filter_model.clone();
            move || {
                let show = fm.n_items() == 0;
                empty_box.set_visible(show);
                if show {
                    if store.n_items() == 0 {
                        empty_title.set_text("No tracks in playlist");
                        empty_sub.set_text(
                            "Drop audio files, folders, or CUE / M3U8 sheets — or press Ctrl+O",
                        );
                    } else {
                        empty_title.set_text("No matching tracks");
                        empty_sub.set_text("Clear or adjust the playlist filter");
                    }
                }
            }
        };
        sync_empty();
        {
            let sync = sync_empty.clone();
            filter_model.connect_items_changed(move |_, _, _, _| sync());
        }
        {
            let sync = sync_empty.clone();
            store.connect_items_changed(move |_, _, _, _| sync());
        }

        let page_overlay = Overlay::new();
        page_overlay.set_child(Some(&scrolled));
        page_overlay.add_overlay(&empty_box);

        // Row activation -> play from this playlist.
        {
            let rc = rc.clone();
            view.connect_activate(move |_, position| {
                rc.borrow_mut().play_track_at(id, position);
            });
        }
        // Drag & drop audio files/folders (single gio::File or multi-file gdk::FileList).
        {
            let rc = rc.clone();
            let target =
                gtk4::DropTarget::new(gtk4::glib::Type::INVALID, gtk4::gdk::DragAction::COPY);
            target.set_types(&[
                gtk4::gdk::FileList::static_type(),
                gtk4::gio::File::static_type(),
            ]);
            target.connect_drop(move |_, value, _, _| {
                let mut collected = Vec::new();
                if let Ok(list) = value.get::<gtk4::gdk::FileList>() {
                    for file in list.files() {
                        if let Some(path) = file.path() {
                            collected.extend(collect_audio_files(&path));
                        }
                    }
                } else if let Ok(file) = value.get::<gtk4::gio::File>() {
                    if let Some(path) = file.path() {
                        collected.extend(collect_audio_files(&path));
                    }
                }
                if collected.is_empty() {
                    return false;
                }
                rc.borrow_mut().add_paths_to_playlist_id(id, collected);
                true
            });
            scrolled.add_controller(target);
        }

        // Tab label with close button.
        let tab_box = GtkBox::new(Orientation::Horizontal, 6);
        let tab_label = Label::new(Some(&name));
        tab_box.append(&tab_label);
        let close_btn = Button::with_label("×");
        {
            let rc = rc.clone();
            close_btn.connect_clicked(move |_| {
                rc.borrow_mut().close_playlist_by_id(id);
            });
        }
        tab_box.append(&close_btn);

        let idx = self.playlists.len();
        self.notebook.append_page(&page_overlay, Some(&tab_box));
        self.playlists.push(Playlist {
            id,
            page: page_overlay,
            tree_model: None,
            store,
            filter,
            sort_model,
            filter_model,
            selection,
            view,
            tab_label,
            close_btn,
            row_popover,
            generation: 0,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        self.sync_tab_close_buttons();
        idx
    }

    /// Library tab constructor: same Playlist shell as regular playlists,
    /// but the model chain is root store -> TreeListModel -> filter ->
    /// selection, and rows render artist/album headers with expanders.
    /// Loaded tracks live in `App::lib_tracks` (see tick routing).
    fn add_library_playlist(&mut self, rc: &Rc<RefCell<App>>, name: String) -> usize {
        // GtkTreeListModel/TreeExpander need GTK 4.10+; the base (4.6)
        // build falls back to the flat sorted library.
        #[cfg(not(feature = "gtk4-modern"))]
        {
            let idx = self.add_playlist_with_id(rc, name, LIBRARY_PLAYLIST_ID);
            self.apply_library_sorter_flat(idx);
            idx
        }
        #[cfg(feature = "gtk4-modern")]
        {
            let id = LIBRARY_PLAYLIST_ID;
            let store = gtk4::gio::ListStore::new::<LibraryNode>();
            let query_rc = self.search_query.clone();
            let filter = CustomFilter::new(move |obj| {
                let q = query_rc.borrow();
                if q.is_empty() {
                    return true;
                }
                let ql = q.to_lowercase();
                let Some(row) = obj.downcast_ref::<gtk4::TreeListRow>() else {
                    return true;
                };
                let Some(node) = row.item().and_downcast::<LibraryNode>() else {
                    return true;
                };
                let matches = |t: &TrackObject| {
                    t.title().to_lowercase().contains(&ql)
                        || t.artist().to_lowercase().contains(&ql)
                        || t.album().to_lowercase().contains(&ql)
                };
                match node.track() {
                    Some(t) => matches(&t),
                    None => {
                        node.label().to_lowercase().contains(&ql)
                            || node.any_track_matches(&matches)
                    }
                }
            });
            // Dummy sorter model kept for Playlist-shape compatibility; the
            // tree order is fixed at build time.
            let sort_model = SortListModel::new(Some(store.clone()), None::<CustomSorter>);
            let tree_model = gtk4::TreeListModel::new(store.clone(), false, false, move |item| {
                let node = item.downcast_ref::<LibraryNode>()?;
                let children = node.children();
                if children.is_empty() {
                    None
                } else {
                    let child_store = gtk4::gio::ListStore::new::<LibraryNode>();
                    for child in &children {
                        child_store.append(child);
                    }
                    Some(child_store.upcast())
                }
            });
            let filter_model = FilterListModel::new(Some(tree_model.clone()), Some(filter.clone()));
            let selection = SingleSelection::new(Some(filter_model.clone()));
            let view = ColumnView::new(Some(selection.clone()));
            let cell_hit = Rc::new(Cell::new(false));

            let exp_col = ColumnViewColumn::new(
                Some(""),
                Some(library_expander_factory(
                    selection.clone(),
                    cell_hit.clone(),
                )),
            );
            exp_col.set_fixed_width(40);
            exp_col.set_resizable(false);
            view.append_column(&exp_col);

            for (title, prop, dim, fixed_w) in [
                ("Title", "title", false, None),
                ("Artist", "artist", true, None),
                ("Album", "album", true, None),
                ("Duration", "duration-text", true, Some(74)),
            ] {
                let col = ColumnViewColumn::new(
                    Some(title),
                    Some(library_label_factory(
                        prop,
                        selection.clone(),
                        cell_hit.clone(),
                        dim,
                    )),
                );
                if let Some(w) = fixed_w {
                    col.set_fixed_width(w);
                    col.set_resizable(false);
                } else {
                    col.set_expand(true);
                    col.set_resizable(true);
                }
                view.append_column(&col);
            }

            let row_popover = PopoverMenu::from_model(Some(&build_row_context_menu()));
            row_popover.set_parent(&view);
            row_popover.set_has_arrow(false);
            {
                let right_click = GestureClick::builder().button(3).build();
                let popover_c = row_popover.clone();
                let fm_c = filter_model.clone();
                let hit_c = cell_hit.clone();
                right_click.connect_pressed(move |_, _, x, y| {
                    let was_cell = hit_c.replace(false);
                    if was_cell && fm_c.n_items() > 0 {
                        popover_c.set_pointing_to(Some(&gtk4::gdk::Rectangle::new(
                            x as i32, y as i32, 1, 1,
                        )));
                        popover_c.popup();
                    }
                });
                view.add_controller(right_click);
            }

            let scrolled = ScrolledWindow::builder()
                .child(&view)
                .hexpand(true)
                .vexpand(true)
                .build();

            let empty_box = GtkBox::new(Orientation::Vertical, 8);
            empty_box.set_halign(gtk4::Align::Center);
            empty_box.set_valign(gtk4::Align::Center);
            empty_box.set_can_target(false);
            let empty_icon = Image::from_icon_name("folder-music-symbolic");
            empty_icon.set_pixel_size(40);
            empty_icon.add_css_class("dim-label");
            let empty_title = Label::new(Some("Library is empty"));
            empty_title.add_css_class("empty-state-title");
            let empty_sub = Label::new(Some(
                "Add a music folder in Settings \u{2192} Music Library",
            ));
            empty_sub.add_css_class("empty-state-sub");
            empty_box.append(&empty_icon);
            empty_box.append(&empty_title);
            empty_box.append(&empty_sub);

            let sync_empty = {
                let empty_box = empty_box.clone();
                let empty_title = empty_title.clone();
                let empty_sub = empty_sub.clone();
                let store = store.clone();
                let fm = filter_model.clone();
                move || {
                    let show = fm.n_items() == 0;
                    empty_box.set_visible(show);
                    if show {
                        if store.n_items() == 0 {
                            empty_title.set_text("Library is empty");
                            empty_sub
                                .set_text("Add a music folder in Settings \u{2192} Music Library");
                        } else {
                            empty_title.set_text("No matching tracks");
                            empty_sub.set_text("Clear or adjust the search filter");
                        }
                    }
                }
            };
            sync_empty();
            {
                let sync = sync_empty.clone();
                filter_model.connect_items_changed(move |_, _, _, _| sync());
            }
            {
                let sync = sync_empty.clone();
                store.connect_items_changed(move |_, _, _, _| sync());
            }

            let page_overlay = Overlay::new();
            page_overlay.set_child(Some(&scrolled));
            page_overlay.add_overlay(&empty_box);

            {
                let rc = rc.clone();
                view.connect_activate(move |_, position| {
                    rc.borrow_mut().play_track_at(id, position);
                });
            }

            // Tab label with close button (hidden for the pinned library tab).
            let tab_box = GtkBox::new(Orientation::Horizontal, 6);
            let tab_label = Label::new(Some(&name));
            tab_box.append(&tab_label);
            let close_btn = Button::with_label("\u{00d7}");
            {
                let rc = rc.clone();
                close_btn.connect_clicked(move |_| {
                    rc.borrow_mut().close_playlist_by_id(id);
                });
            }
            tab_box.append(&close_btn);

            let idx = self.playlists.len();
            self.notebook.append_page(&page_overlay, Some(&tab_box));
            self.playlists.push(Playlist {
                id,
                page: page_overlay,
                tree_model: Some(tree_model),
                store: store.upcast(),
                filter,
                sort_model,
                filter_model,
                selection,
                view,
                tab_label,
                close_btn,
                row_popover,
                generation: 0,
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            });
            self.sync_tab_close_buttons();
            idx
        }
    }

    fn library_index(&self) -> Option<usize> {
        self.playlists
            .iter()
            .position(|p| p.id == LIBRARY_PLAYLIST_ID)
    }

    /// Ensure the pinned Library tab exists iff library roots are set.
    /// The tab is backed by a placeholder entry at index 0 of both
    /// playlist vecs; its paths are never persisted (roots are).
    fn sync_library_tab(&mut self, rc: &Rc<RefCell<App>>) {
        let has_lib = self.library_index().is_some();
        if self.config.library_roots.is_empty() {
            if has_lib {
                if self.playlists.len() <= 1 {
                    // Never leave an orphaned Library tab as the sole tab when
                    // all library roots are removed.
                    self.config.playlists.push(PlaylistData {
                        name: "Playlist 1".to_string(),
                        paths: Vec::new(),
                    });
                    self.add_playlist(rc, "Playlist 1".to_string());
                }
                self.close_playlist_by_id(LIBRARY_PLAYLIST_ID);
            }
            return;
        }
        if has_lib {
            return;
        }
        self.config.playlists.insert(
            0,
            PlaylistData {
                name: "Library".to_string(),
                paths: Vec::new(),
            },
        );
        // Index 0 insertion shifts every other playlist by one.
        self.config.active_playlist += 1;
        let idx = self.add_library_playlist(rc, "Library".to_string());
        let pl = self.playlists.remove(idx);
        self.playlists.insert(0, pl);
        let page = self.playlists[0].page.clone();
        self.notebook.reorder_child(&page, Some(0));
        self.dirty = true;
    }

    /// Rebuild the artist->album->track hierarchy from `lib_tracks`
    /// (kept sorted by artist, album, title, path — the queue order).
    fn rebuild_library_tree(&mut self) {
        let Some(idx) = self.library_index() else {
            return;
        };
        self.lib_tracks.sort_by(|a, b| {
            a.artist()
                .cmp(&b.artist())
                .then_with(|| a.album().cmp(&b.album()))
                .then_with(|| a.title().cmp(&b.title()))
                .then_with(|| a.path().cmp(&b.path()))
        });
        let store = &self.playlists[idx].store;
        store.remove_all();
        #[cfg(feature = "gtk4-modern")]
        if self.playlists[idx].tree_model.is_some() {
            for root in build_library_roots(&self.lib_tracks) {
                store.append(&root);
            }
        } else {
            for t in &self.lib_tracks {
                store.append(t);
            }
        }
        #[cfg(not(feature = "gtk4-modern"))]
        for t in &self.lib_tracks {
            store.append(t);
        }
    }

    /// (Re)scan library roots into the Library tab (on-demand indexing:
    /// nothing is cached on disk beyond the roots themselves).
    fn scan_library(&mut self) {
        let Some(idx) = self.library_index() else {
            return;
        };
        if self.playing_playlist_id == Some(LIBRARY_PLAYLIST_ID) {
            self.playing_playlist_id = None;
            self.set_playing_track(None, false);
            self.mpris_index = None;
            self.last_index = None;
            if let Some(p) = &self.player {
                p.stop();
            }
        }
        let paths = collect_library_paths(&self.config.library_roots);
        self.playlists[idx]
            .cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.playlists[idx].cancel =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.playlists[idx].generation += 1;
        self.lib_tracks.clear();
        self.playlists[idx].store.remove_all();
        if !paths.is_empty() {
            self.spawn_loader(idx, paths);
        }
        self.dirty = true;
    }

    #[cfg(not(feature = "gtk4-modern"))]
    fn apply_library_sorter_flat(&mut self, idx: usize) {
        let sorter = CustomSorter::new(|a, b| {
            let (Some(aa), Some(bb)) = (
                a.downcast_ref::<TrackObject>(),
                b.downcast_ref::<TrackObject>(),
            ) else {
                return gtk4::Ordering::Equal;
            };
            let ord = aa
                .artist()
                .cmp(&bb.artist())
                .then_with(|| aa.album().cmp(&bb.album()))
                .then_with(|| aa.title().cmp(&bb.title()))
                .then_with(|| aa.path().cmp(&bb.path()));
            match ord {
                std::cmp::Ordering::Less => gtk4::Ordering::Smaller,
                std::cmp::Ordering::Greater => gtk4::Ordering::Larger,
                std::cmp::Ordering::Equal => gtk4::Ordering::Equal,
            }
        });
        self.playlists[idx].sort_model.set_sorter(Some(&sorter));
    }

    fn close_playlist_by_id(&mut self, id: u64) {
        if self.playlists.len() <= 1 {
            return;
        }
        if let Some(idx) = self.playlist_index_by_id(id) {
            if self.playing_playlist_id == Some(id) {
                self.playing_playlist_id = None;
                self.set_playing_track(None, false);
                self.mpris_index = None;
                self.last_index = None;
                if let Some(p) = &self.player {
                    p.stop();
                }
            }
            self.playlists[idx]
                .cancel
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.playlists[idx].row_popover.unparent();
            self.notebook.remove_page(Some(idx as u32));
            self.playlists.remove(idx);
            if idx < self.config.playlists.len() {
                self.config.playlists.remove(idx);
            }
            self.sync_tab_close_buttons();
            self.dirty = true;
        }
    }

    fn clear_active_playlist(&mut self) {
        let idx = self.active_idx();
        if self
            .playlists
            .get(idx)
            .is_some_and(|p| p.id == LIBRARY_PLAYLIST_ID)
        {
            // Clearing the library means rescanning its roots.
            self.scan_library();
            return;
        }
        let Some(pl) = self.playlists.get_mut(idx) else {
            return;
        };
        let pid = pl.id;
        pl.cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        pl.cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        pl.generation += 1;
        pl.store.remove_all();
        if let Some(cfg_pl) = self.config.playlists.get_mut(idx) {
            cfg_pl.paths.clear();
        }
        if self.playing_playlist_id == Some(pid) {
            self.playing_playlist_id = None;
            self.set_playing_track(None, false);
            self.mpris_index = None;
            self.last_index = None;
            if let Some(p) = &self.player {
                p.stop();
            }
        }
        self.dirty = true;
    }

    /// "Play Next" for the selected row: queue it in the playing
    /// playlist, or start playback from it in a foreign playlist.
    fn queue_selected_next(&mut self) {
        let idx = self.active_idx();
        let Some(pid) = self.playlists.get(idx).map(|p| p.id) else {
            return;
        };
        let Some(full) = self.selected_full_index(idx) else {
            return;
        };
        if self.playing_playlist_id == Some(pid) {
            if let Some(p) = &self.player {
                p.queue_next(full);
            }
        } else {
            let pos = self.playlists[idx].selection.selected();
            if pos != gtk4::INVALID_LIST_POSITION {
                self.play_track_at(pid, pos);
            }
        }
    }

    fn play_selected_in_active(&mut self) {
        let idx = self.active_idx();
        let Some(pl) = self.playlists.get(idx) else {
            return;
        };
        let pos = pl.selection.selected();
        if pos != gtk4::INVALID_LIST_POSITION {
            let pid = pl.id;
            self.play_track_at(pid, pos);
        }
    }

    fn add_paths_to_playlist_id(&mut self, playlist_id: u64, paths: Vec<PathBuf>) {
        if playlist_id == LIBRARY_PLAYLIST_ID {
            // Route drops onto the Library tab (including GTK 4.6 fallback)
            // into `library_roots` rather than corrupting `config.playlists[0]`.
            self.add_paths_to_library_roots(&paths);
            return;
        }
        let Some(idx) = self.playlist_index_by_id(playlist_id) else {
            return;
        };
        self.add_paths_to_playlist(idx, paths);
    }

    fn add_paths_to_library_roots(&mut self, expanded: &[PathBuf]) {
        let mut roots: Vec<String> = Vec::new();
        for p in expanded {
            if let Some(parent) = p.parent() {
                roots.push(parent.to_string_lossy().into_owned());
            }
        }
        let before = self.config.library_roots.clone();
        self.config.library_roots =
            dedupe_strings(&before.iter().cloned().chain(roots).collect::<Vec<String>>());
        if self.config.library_roots != before {
            self.scan_library();
        }
        self.dirty = true;
    }

    fn add_paths_to_active(&mut self, paths: Vec<PathBuf>) {
        let mut expanded = Vec::new();
        for p in paths {
            expanded.extend(collect_audio_files(&p));
        }
        if expanded.is_empty() {
            return;
        }
        let idx = self.active_idx();
        if self
            .playlists
            .get(idx)
            .is_some_and(|p| p.id == LIBRARY_PLAYLIST_ID)
        {
            // Files added to the Library become roots (their folders).
            self.add_paths_to_library_roots(&expanded);
            return;
        }
        self.add_paths_to_playlist(idx, expanded);
    }

    fn open_external_paths(&mut self, paths: Vec<PathBuf>) {
        let mut expanded = Vec::new();
        for p in paths {
            expanded.extend(collect_audio_files(&p));
        }
        if expanded.is_empty() {
            return;
        }
        // Never append external files into the Library placeholder tab.
        let mut idx = self.active_idx();
        if self
            .playlists
            .get(idx)
            .is_some_and(|p| p.id == LIBRARY_PLAYLIST_ID)
        {
            if let Some(other) = self
                .playlists
                .iter()
                .position(|p| p.id != LIBRARY_PLAYLIST_ID)
            {
                idx = other;
                self.notebook.set_current_page(Some(idx as u32));
            } else {
                return;
            }
        }
        let pid = self.playlists[idx].id;
        let target_gen = self.playlists[idx].generation;
        let first_path = expanded[0].to_string_lossy().into_owned();
        self.pending_autoplay = Some((pid, target_gen, first_path));
        self.startup_cued = true;
        self.add_paths_to_playlist(idx, expanded);
    }

    fn add_paths_to_playlist(&mut self, idx: usize, paths: Vec<PathBuf>) {
        if paths.is_empty() || idx >= self.playlists.len() {
            return;
        }
        // Persist paths immediately (source of truth — see save_config).
        if let Some(pl) = self.config.playlists.get_mut(idx) {
            pl.paths
                .extend(paths.iter().map(|p| p.to_string_lossy().into_owned()));
        }
        self.spawn_loader(idx, paths);
        self.dirty = true;
    }

    fn spawn_loader(&mut self, idx: usize, paths: Vec<PathBuf>) {
        if paths.is_empty() || idx >= self.playlists.len() {
            return;
        }
        let generation = self.playlists[idx].generation;
        let playlist_id = self.playlists[idx].id;
        let cancel = self.playlists[idx].cancel.clone();
        let tx = self.load_tx.clone();
        std::thread::spawn(move || {
            let mut covered: std::collections::HashSet<PathBuf> = Default::default();
            // Pre-scan CUE sheets so their target audio files are covered
            // regardless of alphabetical ordering in `paths`.
            let mut cue_sheets = std::collections::HashMap::new();
            for p in &paths {
                if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let is_cue = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("cue"))
                    .unwrap_or(false);
                if is_cue {
                    if let Ok(sheet) = muktosur_audio::library::cue::load_cue(p) {
                        let dir = p.parent().map(|d| d.to_path_buf()).unwrap_or_default();
                        for cue_file in &sheet.files {
                            covered.insert(dir.join(&cue_file.file));
                        }
                        cue_sheets.insert(p.clone(), sheet);
                    }
                }
            }
            for p in &paths {
                if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let ext = p
                    .extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if ext == "cue" {
                    if let Some(sheet) = cue_sheets.get(p) {
                        let dir = p.parent().map(|d| d.to_path_buf()).unwrap_or_default();
                        for cue_file in &sheet.files {
                            if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                            let audio_path = dir.join(&cue_file.file);
                            covered.insert(audio_path.clone());
                            expand_cue_file(
                                &tx,
                                playlist_id,
                                generation,
                                sheet,
                                cue_file,
                                &audio_path,
                            );
                        }
                    } else if let Err(e) = muktosur_audio::library::cue::load_cue(p) {
                        eprintln!("muktosur: cue {}: {e}", p.display());
                    }
                    continue;
                }
                if ext == "m3u" || ext == "m3u8" {
                    match std::fs::read_to_string(p) {
                        Ok(text) => {
                            let dir = p.parent().map(|d| d.to_path_buf()).unwrap_or_default();
                            for entry in muktosur_audio::library::parse_m3u8(&text, &dir) {
                                if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                                    return;
                                }
                                if covered.contains(&entry.path) {
                                    continue;
                                }
                                covered.insert(entry.path.clone());
                                send_metadata_track(
                                    &tx,
                                    playlist_id,
                                    generation,
                                    &entry.path,
                                    entry.title,
                                );
                            }
                        }
                        Err(e) => eprintln!("muktosur: playlist {}: {e}", p.display()),
                    }
                    continue;
                }
                if covered.contains(p) {
                    continue;
                }
                covered.insert(p.clone());
                send_metadata_track(&tx, playlist_id, generation, p, None);
            }
            if !cancel.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = tx.send(LoadMsg::Done {
                    playlist_id,
                    generation,
                });
            }
        });
        self.dirty = true;
    }

    fn playing_playlist_idx(&self) -> Option<usize> {
        self.playing_playlist_id
            .and_then(|id| self.playlist_index_by_id(id))
    }

    fn list_index_for_object(
        model: &impl IsA<gtk4::gio::ListModel>,
        obj: &TrackObject,
    ) -> Option<usize> {
        let target: &glib::Object = obj.upcast_ref();
        (0..model.n_items())
            .find(|&i| model.item(i).as_ref() == Some(target))
            .map(|i| i as usize)
    }

    fn on_playlist_resorted(&mut self, playlist_id: u64) {
        if self.playing_playlist_id != Some(playlist_id) {
            return;
        }
        let Some(idx) = self.playlist_index_by_id(playlist_id) else {
            return;
        };
        let Some(playing) = self.playing_track.clone() else {
            return;
        };
        let Some(new_idx) = Self::list_index_for_object(&self.playlists[idx].sort_model, &playing)
        else {
            return;
        };
        let items = self.store_queue_items(idx);
        if let Some(p) = &self.player {
            p.update_queue_items(items, new_idx);
        }
        self.mpris_index = Some(new_idx);
        self.last_index = Some(new_idx);
    }

    fn play_track_at(&mut self, playlist_id: u64, filtered_position: u32) {
        let Some(idx) = self.playlist_index_by_id(playlist_id) else {
            return;
        };
        #[cfg(feature = "gtk4-modern")]
        if playlist_id == LIBRARY_PLAYLIST_ID {
            // Tree rows: headers toggle expansion, tracks play.
            let Some(item) = self.playlists[idx].filter_model.item(filtered_position) else {
                return;
            };
            let Some(row) = item.downcast::<gtk4::TreeListRow>().ok() else {
                return;
            };
            let Some(node) = row.item().and_downcast::<LibraryNode>() else {
                return;
            };
            match node.track() {
                Some(obj) => {
                    let Some(full_idx) = self.lib_tracks.iter().position(|t| t == &obj) else {
                        return;
                    };
                    let items = self.store_queue_items(idx);
                    self.notebook.set_current_page(Some(idx as u32));
                    self.playing_playlist_id = Some(playlist_id);
                    self.set_playing_track(Some(obj), true);
                    if let Some(player) = &self.player {
                        player.play_queue_items(items, full_idx);
                    }
                    self.last_index = None;
                    self.mpris_index = None;
                }
                None => {
                    let expanded = row.is_expanded();
                    row.set_expanded(!expanded);
                }
            }
            return;
        }
        let Some(obj) = self.playlists[idx]
            .filter_model
            .item(filtered_position)
            .and_downcast::<TrackObject>()
        else {
            return;
        };
        let Some(full_idx) = Self::list_index_for_object(&self.playlists[idx].sort_model, &obj)
        else {
            return;
        };
        let items = self.store_queue_items(idx);
        self.notebook.set_current_page(Some(idx as u32));
        self.playing_playlist_id = Some(playlist_id);
        self.set_playing_track(Some(obj), true);
        if let Some(player) = &self.player {
            player.play_queue_items(items, full_idx);
        }
        self.last_index = None;
        self.mpris_index = None;
    }

    fn toggle_play(&mut self) {
        let Some(player) = self.player.clone() else {
            return;
        };
        match player.state() {
            PlayerState::Playing | PlayerState::Seeking => player.pause(),
            PlayerState::Paused => player.resume(),
            PlayerState::Stopped | PlayerState::Ended => {
                if player.current_index().is_some() && self.playing_playlist_idx().is_some() {
                    player.restart();
                } else {
                    let idx = self.active_idx();
                    let items = self.store_queue_items(idx);
                    if !items.is_empty() {
                        let start = self
                            .selected_full_index(idx)
                            .unwrap_or(0)
                            .min(items.len() - 1);
                        self.playing_playlist_id = Some(self.playlists[idx].id);
                        let next_obj = if self.playlists[idx].id == LIBRARY_PLAYLIST_ID {
                            self.lib_tracks.get(start).cloned()
                        } else {
                            self.playlists[idx]
                                .sort_model
                                .item(start as u32)
                                .and_downcast::<TrackObject>()
                        };
                        self.set_playing_track(next_obj, true);
                        self.mpris_index = None;
                        player.play_queue_items(items, start);
                    }
                }
            }
        }
    }

    fn store_queue_items(&self, idx: usize) -> Vec<muktosur_audio::engine::QueueItem> {
        if self.playlists[idx].id == LIBRARY_PLAYLIST_ID {
            return self
                .lib_tracks
                .iter()
                .map(|o| muktosur_audio::engine::QueueItem {
                    path: PathBuf::from(o.path()),
                    start: if o.cue_end() > 0 {
                        Some(o.cue_start())
                    } else {
                        None
                    },
                    end: if o.cue_end() > 0 {
                        Some(o.cue_end())
                    } else {
                        None
                    },
                })
                .collect();
        }
        let model = &self.playlists[idx].sort_model;
        let mut out = Vec::new();
        for i in 0..model.n_items() {
            if let Some(o) = model.item(i).and_downcast::<TrackObject>() {
                out.push(muktosur_audio::engine::QueueItem {
                    path: PathBuf::from(o.path()),
                    start: if o.cue_end() > 0 {
                        Some(o.cue_start())
                    } else {
                        None
                    },
                    end: if o.cue_end() > 0 {
                        Some(o.cue_end())
                    } else {
                        None
                    },
                });
            }
        }
        out
    }

    fn selected_full_index(&self, idx: usize) -> Option<usize> {
        let pl = &self.playlists[idx];
        let pos = pl.selection.selected();
        #[cfg(feature = "gtk4-modern")]
        if pl.id == LIBRARY_PLAYLIST_ID {
            let item = pl.filter_model.item(pos)?;
            let row = item.downcast::<gtk4::TreeListRow>().ok()?;
            let node = row.item()?.downcast::<LibraryNode>().ok()?;
            let track = node.track()?;
            return self.lib_tracks.iter().position(|t| t == &track);
        }
        let obj = pl.filter_model.item(pos).and_downcast::<TrackObject>()?;
        Self::list_index_for_object(&pl.sort_model, &obj)
    }

    fn current_track_object(&self, full_index: usize) -> Option<TrackObject> {
        if self.playing_playlist_id == Some(LIBRARY_PLAYLIST_ID) {
            return self.lib_tracks.get(full_index).cloned();
        }
        let idx = self.playing_playlist_idx()?;
        self.playlists[idx]
            .sort_model
            .item(full_index as u32)
            .and_downcast::<TrackObject>()
    }

    fn active_playlist_summary(&mut self) -> String {
        let idx = self.active_idx();
        let Some(pl) = self.playlists.get(idx) else {
            return String::new();
        };
        let is_library = pl.id == LIBRARY_PLAYLIST_ID;
        let cache_id = pl.id;
        let cache_gen = pl.generation;
        let count = if is_library {
            self.lib_tracks.len() as u32
        } else {
            pl.store.n_items()
        };
        if let Some((cid, cgen, cached_count, text)) = &self.summary_cache {
            if *cid == cache_id && *cgen == cache_gen && *cached_count == count {
                return text.clone();
            }
        }
        let text = if count == 0 {
            "Empty playlist".to_string()
        } else if is_library {
            let total_secs: u64 = self
                .lib_tracks
                .iter()
                .map(|t| {
                    if t.sample_rate() > 0 {
                        t.duration_frames() / t.sample_rate() as u64
                    } else {
                        0
                    }
                })
                .sum();
            let dur = format_time(total_secs, 1);
            let noun = if count == 1 { "track" } else { "tracks" };
            format!("{count} {noun} ({dur})")
        } else {
            let mut total_secs = 0u64;
            for i in 0..count {
                if let Some(t) = pl.store.item(i).and_downcast::<TrackObject>() {
                    let r = t.sample_rate();
                    if r > 0 {
                        total_secs += t.duration_frames() / r as u64;
                    }
                }
            }
            let dur = format_time(total_secs, 1);
            let noun = if count == 1 { "track" } else { "tracks" };
            format!("{count} {noun} ({dur})")
        };
        self.summary_cache = Some((cache_id, cache_gen, count, text.clone()));
        text
    }

    fn sync_volume_widgets(&self, db: f64) {
        let icon = if db <= -39.9 {
            "audio-volume-muted-symbolic"
        } else if db <= -18.0 {
            "audio-volume-low-symbolic"
        } else if db <= -6.0 {
            "audio-volume-medium-symbolic"
        } else {
            "audio-volume-high-symbolic"
        };
        if self.vol_btn.icon_name().as_deref() != Some(icon) {
            self.vol_btn.set_icon_name(icon);
        }
        let badge = format_volume_badge(db);
        if self.vol_db_btn.label().as_deref() != Some(badge.as_str()) {
            self.vol_db_btn.set_label(&badge);
        }
    }

    /// Apply a volume change everywhere (engine, MPRIS, widgets, config).
    /// Used by the slider handler and by `toggle_mute`, whose `set_value`
    /// fires the slider handler synchronously while a borrow is already
    /// held — there the handler bails (see its `try_borrow_mut`) and this
    /// call performs the update instead.
    fn apply_volume(&mut self, db: f64) {
        self.config.volume_db = db;
        if let Some(p) = &self.player {
            p.set_volume_db(db);
        }
        if let Some(m) = &self.mpris {
            m.set_volume(db_to_gain_pub(db));
        }
        self.sync_volume_widgets(db);
        self.dirty = true;
    }

    fn toggle_mute(&mut self) {
        let cur = self.volume_adj.value();
        if cur <= -39.9 {
            let restore = self.pre_mute_volume_db.take().unwrap_or(0.0);
            self.volume_adj.set_value(restore);
            self.apply_volume(restore);
        } else {
            self.pre_mute_volume_db = Some(cur);
            self.volume_adj.set_value(-40.0);
            self.apply_volume(-40.0);
        }
    }

    fn update_status_footer(&mut self, state: PlayerState, info: Option<StreamInfo>) {
        let state_str = match state {
            PlayerState::Stopped => "Stopped",
            PlayerState::Playing => "Playing",
            PlayerState::Paused => "Paused",
            PlayerState::Seeking => "Seeking",
            PlayerState::Ended => "Ended",
        };
        let summary = self.active_playlist_summary();

        let (badge_text, badge_kind, state_text, format_text) = if state == PlayerState::Stopped {
            if let Some(err) = self.player.as_ref().and_then(|p| p.last_error()) {
                (
                    "ERROR",
                    StatusBadgeKind::Error,
                    format!("Stopped • {err}"),
                    summary,
                )
            } else if let Some(info) = info {
                let (badge_t, _, device) = self.signal_path_details(info);
                (
                    badge_t,
                    StatusBadgeKind::Idle,
                    format!("{state_str} • {device}"),
                    format!(
                        "{} / {}-bit • {} ch • {summary}",
                        format_sample_rate_khz(info.sample_rate),
                        info.bits_per_sample,
                        info.channels,
                    ),
                )
            } else {
                (
                    "IDLE",
                    StatusBadgeKind::Idle,
                    "Stopped • no track loaded".to_string(),
                    summary,
                )
            }
        } else if let Some(info) = info {
            let (badge_t, badge_k, device) = self.signal_path_details(info);
            let effective_kind =
                if state == PlayerState::Paused && badge_k != StatusBadgeKind::Warning {
                    StatusBadgeKind::Idle
                } else {
                    badge_k
                };
            (
                badge_t,
                effective_kind,
                format!("{state_str} • {device}"),
                format!(
                    "{} / {}-bit • {} ch • {summary}",
                    format_sample_rate_khz(info.sample_rate),
                    info.bits_per_sample,
                    info.channels,
                ),
            )
        } else {
            (
                "IDLE",
                StatusBadgeKind::Idle,
                format!("{state_str} • no track loaded"),
                summary,
            )
        };

        let mut state_text = state_text;
        if let Some(p) = &self.player {
            let mut modes: Vec<&str> = Vec::new();
            if p.shuffle() {
                modes.push("Shuffle");
            }
            match p.repeat_mode() {
                RepeatMode::All => modes.push("Repeat All"),
                RepeatMode::One => modes.push("Repeat One"),
                RepeatMode::Off => {}
            }
            if !modes.is_empty() {
                state_text.push_str(" \u{2022} ");
                state_text.push_str(&modes.join(" \u{2022} "));
            }
        }
        if self.status_badge.text() != badge_text {
            self.status_badge.set_text(badge_text);
        }
        if self.last_badge_kind != Some(badge_kind) {
            if let Some(prev) = self.last_badge_kind {
                self.status_badge.remove_css_class(prev.css_class());
            }
            self.status_badge.add_css_class(badge_kind.css_class());
            self.last_badge_kind = Some(badge_kind);
        }
        if self.status_state_label.text() != state_text.as_str() {
            self.status_state_label.set_text(&state_text);
        }
        if self.status_format_label.text() != format_text.as_str() {
            self.status_format_label.set_text(&format_text);
        }
    }

    fn signal_path_details(&self, info: StreamInfo) -> (&'static str, StatusBadgeKind, String) {
        let out_rate = self.player.as_ref().map(|p| p.output_rate()).unwrap_or(0);
        let rg_off = self.config.rg_mode == "off";
        let dsp_off = self.config.volume_db == 0.0
            && rg_off
            && self.config.eq_bands.is_empty()
            && self.config.crossfeed.is_none();
        let hw_path = self
            .player
            .as_ref()
            .map(|p| p.output_is_bit_perfect())
            .unwrap_or(false);
        let (badge_text, badge_kind) =
            classify_status_badge(hw_path, dsp_off, out_rate, info.sample_rate);
        let backend = self.player.as_ref().and_then(|p| p.output_backend());
        let device = if self.config.output_device == "pipewire"
            || self.config.output_device.starts_with("pipewire:")
        {
            "PipeWire".to_string()
        } else if self.config.output_device == "pulse" {
            "PulseAudio".to_string()
        } else if self.config.output_device.starts_with("hw:") && !hw_path {
            match backend {
                Some("PipeWire") if self.config.exclusive => "PipeWire (fallback)".to_string(),
                Some("PipeWire") => "PipeWire".to_string(),
                Some("PulseAudio") if self.config.exclusive => "PulseAudio (fallback)".to_string(),
                Some(b) => b.to_string(),
                None => "shared".to_string(),
            }
        } else if self.config.output_device == "default" {
            "ALSA default".to_string()
        } else {
            self.config.output_device.clone()
        };
        (badge_text, badge_kind, device)
    }

    fn save_config(&mut self) {
        // Playlist names/paths in config are maintained incrementally
        // at add/remove time (the async-loaded stores are only a view;
        // collecting paths from them here would lose tracks whose
        // metadata has not loaded yet).
        self.config.active_playlist = self.active_idx();
        self.config.window_width = self.window.width();
        self.config.window_height = self.window.height();
        if let Err(e) = self.config.save() {
            eprintln!("muktosur: save config: {e}");
        }
        self.dirty = false;
        self.last_save = Instant::now();
    }

    fn tick(&mut self) {
        // Drain metadata loader messages (time-bounded to keep GTK responsive).
        let mut tracks_added = 0usize;
        let mut lib_dirty = false;
        loop {
            if tracks_added >= 200 {
                break;
            }
            match self.load_rx.try_recv() {
                Ok(LoadMsg::Track {
                    playlist_id,
                    generation,
                    data,
                }) => {
                    if playlist_id == LIBRARY_PLAYLIST_ID {
                        if let Some(idx) = self.library_index() {
                            if self.playlists[idx].generation == generation {
                                self.lib_tracks.push(TrackObject::new(&data));
                                tracks_added += 1;
                                lib_dirty = true;
                            }
                        }
                    } else if let Some(idx) = self.playlist_index_by_id(playlist_id) {
                        if self.playlists[idx].generation == generation {
                            self.playlists[idx].store.append(&TrackObject::new(&data));
                            tracks_added += 1;
                        }
                    }
                }
                Ok(LoadMsg::Done {
                    playlist_id,
                    generation,
                }) => {
                    let matches_gen = self
                        .playlist_index_by_id(playlist_id)
                        .is_some_and(|idx| self.playlists[idx].generation == generation);
                    if !matches_gen {
                        continue;
                    }
                    self.dirty = true;
                    if playlist_id == LIBRARY_PLAYLIST_ID {
                        self.rebuild_library_tree();
                        if !self.startup_cued
                            && self.library_index() == Some(self.active_idx())
                            && !self.lib_tracks.is_empty()
                        {
                            self.playing_playlist_id = Some(LIBRARY_PLAYLIST_ID);
                            self.set_playing_track(self.lib_tracks.first().cloned(), false);
                            if let Some(p) = &self.player {
                                let lidx = self.library_index().unwrap();
                                let items = self.store_queue_items(lidx);
                                p.load_queue_items(items, 0);
                            }
                            self.startup_cued = true;
                        }
                    } else if let Some((pid, target_gen, target_path)) =
                        self.pending_autoplay.clone()
                    {
                        if pid == playlist_id && target_gen == generation {
                            self.pending_autoplay = None;
                            if let Some(idx) = self.playlist_index_by_id(pid) {
                                let items = self.store_queue_items(idx);
                                if !items.is_empty() {
                                    let start_idx = items
                                        .iter()
                                        .position(|it| {
                                            it.path.to_string_lossy() == target_path
                                        })
                                        .unwrap_or(0);
                                    self.playing_playlist_id = Some(pid);
                                    let obj = self.playlists[idx]
                                        .sort_model
                                        .item(start_idx as u32)
                                        .and_downcast::<TrackObject>();
                                    self.set_playing_track(obj, true);
                                    self.mpris_index = None;
                                    self.last_index = None;
                                    self.startup_cued = true;
                                    if let Some(p) = &self.player {
                                        p.play_queue_items(items, start_idx);
                                    }
                                }
                            }
                        }
                    } else if !self.startup_cued {
                        let active = self.active_idx();
                        if self.playlists.get(active).map(|p| p.id) == Some(playlist_id) {
                            let items = self.store_queue_items(active);
                            if !items.is_empty() {
                                self.playing_playlist_id = Some(playlist_id);
                                let obj = self.playlists[active]
                                    .sort_model
                                    .item(0)
                                    .and_downcast::<TrackObject>();
                                self.set_playing_track(obj, false);
                                if let Some(p) = &self.player {
                                    p.load_queue_items(items, 0);
                                }
                                self.startup_cued = true;
                            }
                        }
                    }
                }
                Ok(LoadMsg::TagWritten { path, saved, error }) => {
                    self.on_tag_written(&path, saved, error);
                }
                Ok(LoadMsg::Cover { generation, data }) => {
                    if generation == self.cover_gen {
                        match data {
                            Some(bytes) => {
                                match gtk4::gdk::Texture::from_bytes(&gtk4::glib::Bytes::from(
                                    &bytes,
                                )) {
                                    Ok(tex) => {
                                        self.cover_pic.set_visible(true);
                                        self.cover_pic.set_paintable(Some(&tex));
                                    }
                                    Err(_) => {
                                        self.cover_pic.set_paintable(None::<&gtk4::gdk::Texture>);
                                        self.cover_pic.set_visible(false);
                                    }
                                }
                            }
                            None => {
                                self.cover_pic.set_paintable(None::<&gtk4::gdk::Texture>);
                                self.cover_pic.set_visible(false);
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }

        if lib_dirty {
            self.rebuild_library_tree();
        }

        if let Some(player) = self.player.clone() {
            let state = player.state();
            let pos = player.position_frames();
            let cur_idx = player.current_index();
            let info = player.current_info();

            let is_active_state = matches!(
                state,
                PlayerState::Playing | PlayerState::Seeking | PlayerState::Paused
            );
            let want_icon = if matches!(state, PlayerState::Playing | PlayerState::Seeking) {
                "media-playback-pause-symbolic"
            } else {
                "media-playback-start-symbolic"
            };
            if self.play_btn.icon_name().as_deref() != Some(want_icon) {
                self.play_btn.set_icon_name(want_icon);
            }

            // Reflect externally-set volume (MPRIS SetVolume writes the
            // engine directly) in config + slider. `set_value` here is
            // safe: the tick holds the borrow, so the slider handler
            // bails via `try_borrow_mut` and we update state ourselves.
            let pv = player.volume_db();
            if pv.is_finite() && (pv - self.config.volume_db).abs() > 0.05 {
                self.config.volume_db = pv;
                self.volume_adj.set_value(pv);
                self.sync_volume_widgets(pv);
                self.dirty = true;
            }
            // Library tree: expand everything while searching so matches
            // in collapsed albums/artists stay visible.
            if let Some(lidx) = self.library_index() {
                let want_expand = !self.search_query.borrow().is_empty();
                if want_expand != self.lib_autoexpand {
                    self.lib_autoexpand = want_expand;
                    if let Some(tm) = &self.playlists[lidx].tree_model {
                        tm.set_autoexpand(want_expand);
                    }
                }
            }
            // Sync shuffle/repeat widgets + MPRIS mirrors from engine state
            // (MPRIS clients may have changed them).
            let sh = player.shuffle();
            if self.shuffle_btn.is_active() != sh {
                self.shuffle_btn.set_active(sh);
            }
            let rm = player.repeat_mode();
            let (rep_icon, rep_on) = match rm {
                RepeatMode::Off => ("media-playlist-repeat-symbolic", false),
                RepeatMode::All => ("media-playlist-repeat-symbolic", true),
                RepeatMode::One => ("media-playlist-repeat-song-symbolic", true),
            };
            if self.repeat_btn.icon_name().as_deref() != Some(rep_icon) {
                self.repeat_btn.set_icon_name(rep_icon);
            }
            if rep_on {
                if !self.repeat_btn.has_css_class("toggle-on") {
                    self.repeat_btn.add_css_class("toggle-on");
                }
            } else if self.repeat_btn.has_css_class("toggle-on") {
                self.repeat_btn.remove_css_class("toggle-on");
            }
            if let Some(m) = &self.mpris {
                if self.mpris_repeat != rm {
                    m.set_loop_status(rm);
                    self.mpris_repeat = rm;
                }
                if self.mpris_shuffle != sh {
                    m.set_shuffle(sh);
                    self.mpris_shuffle = sh;
                }
            }

            let track_obj = cur_idx.and_then(|i| self.current_track_object(i));
            let (dur_frames, rate) = match &track_obj {
                Some(t) => (t.duration_frames(), t.sample_rate()),
                None => (0, info.map(|i| i.sample_rate).unwrap_or(48_000)),
            };
            let cue_start = track_obj.as_ref().map(|t| t.cue_start()).unwrap_or(0);
            let pos_rel = pos.saturating_sub(cue_start);
            if !self.user_seeking {
                self.seek_adj.set_upper(dur_frames as f64);
                self.seek_adj.set_value(pos_rel as f64);
            }
            let elapsed_str = format_time(pos_rel, rate);
            if self.elapsed_label.text() != elapsed_str.as_str() {
                self.elapsed_label.set_text(&elapsed_str);
            }
            let dur_str = format_time(dur_frames, rate);
            if self.duration_label.text() != dur_str.as_str() {
                self.duration_label.set_text(&dur_str);
            }
            let np_title = track_obj
                .as_ref()
                .map(|t| t.title())
                .unwrap_or_else(|| "No track loaded".to_string());
            if self.np_title_label.text() != np_title.as_str() {
                self.np_title_label.set_text(&np_title);
            }
            let np_artist = match &track_obj {
                Some(t) => [t.artist(), t.album()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" • "),
                None => String::new(),
            };
            if self.np_artist_label.text() != np_artist.as_str() {
                self.np_artist_label.set_text(&np_artist);
            }
            self.update_status_footer(state, info);
            if let Some(m) = &self.mpris {
                if matches!(state, PlayerState::Playing | PlayerState::Seeking) {
                    m.set_position(pos_rel, rate);
                }
            }

            if track_obj.is_some() {
                self.set_playing_track(track_obj.clone(), is_active_state);
            } else {
                self.set_playing_track(None, false);
            }

            // Selection + MPRIS metadata follow the audible track on
            // track *change* only. Retrying while the async loader has
            // not landed the row yet is fine (meta stays unsent), but
            // never override the user's selection afterwards: fighting
            // a click selection between the two halves of a double-click
            // swallowed row activation (first double-click did nothing).
            if let Some(i) = cur_idx {
                let meta_sent = self.mpris_index == cur_idx;
                if !meta_sent {
                    self.select_current_row(i);
                    if let Some(t) = &track_obj {
                        self.cover_gen += 1;
                        let gen = self.cover_gen;
                        let tx = self.load_tx.clone();
                        let cover_path = PathBuf::from(t.path());
                        std::thread::spawn(move || {
                            let data = load_cover_bytes(&cover_path);
                            let _ = tx.send(LoadMsg::Cover {
                                generation: gen,
                                data,
                            });
                        });
                        if let Some(m) = &self.mpris {
                            m.set_metadata(
                                &t.title(),
                                &t.artist(),
                                &t.album(),
                                t.duration_frames(),
                                t.sample_rate(),
                                &t.path(),
                                t.cue_start(),
                            );
                            m.seeked(pos_rel, rate);
                        }
                        self.mpris_index = cur_idx;
                    }
                }
            } else if self.mpris_index.is_some() {
                self.cover_gen += 1;
                self.cover_pic.set_paintable(None::<&gtk4::gdk::Paintable>);
                self.cover_pic.set_visible(false);
                self.mpris_index = None;
                if let Some(m) = &self.mpris {
                    m.set_position(0, rate);
                }
            }
            self.last_index = cur_idx;
            if state != self.last_state {
                self.last_state = state;
                if let Some(m) = &self.mpris {
                    m.set_playback_status(state);
                    if state == PlayerState::Playing {
                        // Rebase MPRIS's internal position clock so its
                        // extrapolated Position tracks our playback.
                        m.seeked(pos_rel, rate);
                    }
                }
            }
        }

        if self.dirty && self.last_save.elapsed() >= Duration::from_secs(1) {
            self.save_config();
        }
    }

    /// Handle completion of a background tag write: refresh playlist rows
    /// (and force an MPRIS metadata resend if the playing track changed),
    /// or report the error back into the still-open dialog.
    fn on_tag_written(&mut self, path_str: &str, saved: Option<TagUpdate>, error: Option<String>) {
        // Only touch the open dialog if it is still editing this exact path;
        // never let a late result from a closed dialog close/overwrite another.
        let matching_ed = if self
            .tag_editor
            .as_ref()
            .is_some_and(|ed| ed.path == path_str)
        {
            self.tag_editor.take()
        } else {
            None
        };
        if let Some(e) = error {
            if let Some(ed) = matching_ed {
                ed.status.set_text(&format!("Failed to write tags: {e}"));
                ed.save_btn.set_sensitive(true);
                for entry in &ed.entries {
                    entry.set_sensitive(true);
                }
                self.tag_editor = Some(ed);
            } else {
                eprintln!("muktosur: failed to write tags for {path_str}: {e}");
            }
            return;
        }
        let update = saved.unwrap_or_default();
        let path = PathBuf::from(path_str);
        let new_title = update.title.unwrap_or_else(|| {
            path.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        let new_artist = update.artist.unwrap_or_default();
        let new_album = update.album.unwrap_or_default();
        let playing_matches = self
            .playing_track
            .as_ref()
            .is_some_and(|p| p.path() == path_str);
        for pl in &self.playlists {
            if pl.id == LIBRARY_PLAYLIST_ID {
                continue;
            }
            let n = pl.store.n_items();
            for i in 0..n {
                if let Some(obj) = pl.store.item(i).and_downcast::<TrackObject>() {
                    if obj.path() == path_str && obj.cue_start() == 0 && obj.cue_end() == 0 {
                        obj.set_title(new_title.clone());
                        obj.set_artist(new_artist.clone());
                        obj.set_album(new_album.clone());
                        pl.store.items_changed(i, 1, 1);
                    }
                }
            }
            pl.filter.changed(FilterChange::Different);
        }
        // Always keep Library tab tracks in sync (even when edited from a playlist).
        let mut lib_changed = false;
        for obj in &self.lib_tracks {
            if obj.path() == path_str && obj.cue_start() == 0 && obj.cue_end() == 0 {
                obj.set_title(new_title.clone());
                obj.set_artist(new_artist.clone());
                obj.set_album(new_album.clone());
                lib_changed = true;
            }
        }
        if lib_changed {
            self.rebuild_library_tree();
        }
        if playing_matches {
            self.np_title_label.set_text(&new_title);
            let np_artist = [new_artist.as_str(), new_album.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" \u{2022} ");
            self.np_artist_label.set_text(&np_artist);
            // Force the tick to resend MPRIS metadata for the edited track.
            self.mpris_index = None;
        }
        if let Some(ed) = matching_ed {
            ed.window.close();
        }
    }

    fn select_current_row(&mut self, full_index: usize) {
        let Some(idx) = self.playing_playlist_idx() else {
            return;
        };
        let pl = &self.playlists[idx];
        #[cfg(feature = "gtk4-modern")]
        if pl.id == LIBRARY_PLAYLIST_ID {
            let Some(track) = self.lib_tracks.get(full_index) else {
                return;
            };
            for i in 0..pl.filter_model.n_items() {
                let matches = pl
                    .filter_model
                    .item(i)
                    .and_downcast::<gtk4::TreeListRow>()
                    .and_then(|r| r.item())
                    .and_downcast::<LibraryNode>()
                    .and_then(|n| n.track())
                    .is_some_and(|t| &t == track);
                if matches {
                    if pl.selection.selected() != i {
                        pl.selection.select_item(i, true);
                        pl.view.scroll_to(i, None, ListScrollFlags::SELECT, None);
                    }
                    return;
                }
            }
            return;
        }
        let Some(target_obj) = pl.sort_model.item(full_index as u32) else {
            return;
        };
        for i in 0..pl.filter_model.n_items() {
            if pl.filter_model.item(i).as_ref() == Some(&target_obj) {
                // If the user already selected this row (e.g. just
                // double-clicked it), leave selection and scroll
                // position untouched — never yank the view.
                if pl.selection.selected() != i {
                    pl.selection.select_item(i, true);
                    #[cfg(feature = "gtk4-modern")]
                    pl.view.scroll_to(i, None, ListScrollFlags::SELECT, None);
                    #[cfg(not(feature = "gtk4-modern"))]
                    pl.selection.set_selected(i);
                }
                return;
            }
        }
    }

    fn hot_swap_player(&mut self) {
        let (prev_state, prev_idx, prev_pos, prev_repeat, prev_shuffle) = match &self.player {
            Some(p) => (
                p.state(),
                p.current_index(),
                p.position_frames(),
                p.repeat_mode(),
                p.shuffle(),
            ),
            None => (PlayerState::Stopped, None, 0, RepeatMode::Off, false),
        };
        let playing_idx = self.playing_playlist_idx();

        // Drop the old engine first so ALSA/Pulse releases the device cleanly.
        self.player = None;
        if let Ok(mut slot) = self.player_ref.lock() {
            *slot = std::sync::Weak::new();
        }

        let new_player = make_player(&self.config);
        new_player.set_repeat(prev_repeat);
        new_player.set_shuffle(prev_shuffle);
        if let Ok(mut slot) = self.player_ref.lock() {
            *slot = std::sync::Arc::downgrade(&new_player);
        }
        if let (Some(pl_idx), Some(idx)) = (playing_idx, prev_idx) {
            let items = self.store_queue_items(pl_idx);
            if idx < items.len() {
                match prev_state {
                    PlayerState::Playing | PlayerState::Seeking => {
                        new_player.play_queue_items(items, idx);
                        if prev_pos > 0 {
                            new_player.seek(prev_pos);
                        }
                    }
                    PlayerState::Paused => {
                        new_player.play_queue_items(items, idx);
                        if prev_pos > 0 {
                            new_player.seek(prev_pos);
                        }
                        new_player.pause();
                    }
                    PlayerState::Stopped | PlayerState::Ended => {
                        new_player.load_queue_items(items, idx);
                    }
                }
            }
        }
        self.player = Some(new_player);
        self.mpris_index = None;
        self.last_index = None;
    }

    fn on_seek_committed(&self, frames: u64) {
        // `frames` is track-relative (cue-aware); the engine seeks in
        // absolute file frames.
        if let Some(p) = &self.player {
            let cue_start = p
                .current_index()
                .and_then(|i| self.current_track_object(i))
                .map(|t| t.cue_start())
                .unwrap_or(0);
            p.seek(cue_start + frames);
            if let Some(m) = &self.mpris {
                let rate = p.current_info().map(|i| i.sample_rate).unwrap_or(48_000);
                m.seeked(frames, rate);
            }
        }
    }

    fn remove_selected(&mut self) {
        let idx = self.active_idx();
        if self
            .playlists
            .get(idx)
            .is_some_and(|p| p.id == LIBRARY_PLAYLIST_ID)
        {
            // Remove from the library session list only; a rescan brings
            // it back (roots are the source of truth, like playlist files).
            let Some(full) = self.selected_full_index(idx) else {
                return;
            };
            let was_playing = self.playing_playlist_id == Some(LIBRARY_PLAYLIST_ID);
            let cur_idx = if was_playing {
                self.player.as_ref().and_then(|p| p.current_index())
            } else {
                None
            };
            if full < self.lib_tracks.len() {
                self.lib_tracks.remove(full);
            }
            self.rebuild_library_tree();
            if was_playing {
                if let Some(player) = self.player.clone() {
                    let items = self.store_queue_items(idx);
                    if items.is_empty() {
                        player.stop();
                        self.playing_playlist_id = None;
                        self.set_playing_track(None, false);
                        self.mpris_index = None;
                        self.last_index = None;
                    } else if cur_idx == Some(full) {
                        player.stop();
                        let next_idx = full.min(items.len() - 1);
                        self.set_playing_track(self.lib_tracks.get(next_idx).cloned(), false);
                        player.load_queue_items(items, next_idx);
                        self.mpris_index = None;
                        self.last_index = None;
                    } else if let Some(c) = cur_idx {
                        let new_c = if c > full { c - 1 } else { c };
                        player.update_queue_items(items, new_c);
                        if self.mpris_index == Some(c) {
                            self.mpris_index = Some(new_c);
                        }
                        if self.last_index == Some(c) {
                            self.last_index = Some(new_c);
                        }
                    }
                }
            }
            self.dirty = true;
            return;
        }
        let Some(full) = self.selected_full_index(idx) else {
            return;
        };
        let Some(obj) = self.playlists[idx]
            .sort_model
            .item(full as u32)
            .and_downcast::<TrackObject>()
        else {
            return;
        };
        let p = obj.path();
        if let Some(pl) = self.config.playlists.get_mut(idx) {
            if let Some(pos) = pl.paths.iter().position(|x| x == &p) {
                pl.paths.remove(pos);
            }
        }
        if let Some(store_idx) = Self::list_index_for_object(&self.playlists[idx].store, &obj) {
            self.playlists[idx].store.remove(store_idx as u32);
        }
        if self.playing_playlist_idx() == Some(idx) {
            if let Some(player) = self.player.clone() {
                let cur_idx = player.current_index();
                let items = self.store_queue_items(idx);
                if items.is_empty() {
                    player.stop();
                    self.playing_playlist_id = None;
                    self.set_playing_track(None, false);
                    self.mpris_index = None;
                    self.last_index = None;
                } else if cur_idx == Some(full) {
                    player.stop();
                    let next_idx = full.min(items.len() - 1);
                    let next_obj = self.playlists[idx]
                        .sort_model
                        .item(next_idx as u32)
                        .and_downcast::<TrackObject>();
                    self.set_playing_track(next_obj, false);
                    player.load_queue_items(items, next_idx);
                    self.mpris_index = None;
                    self.last_index = None;
                } else if let Some(c) = cur_idx {
                    let new_c = if c > full { c - 1 } else { c };
                    player.update_queue_items(items, new_c);
                    if self.mpris_index == Some(c) {
                        self.mpris_index = Some(new_c);
                    }
                    if self.last_index == Some(c) {
                        self.last_index = Some(new_c);
                    }
                }
            }
        }
        self.dirty = true;
    }
}

#[cfg(not(feature = "gtk4-modern"))]
#[allow(deprecated)]
fn show_file_chooser_native<F>(
    title: &str,
    window: &impl IsA<Window>,
    action: gtk4::FileChooserAction,
    select_multiple: bool,
    suggested_name: Option<&str>,
    filter: Option<&FileFilter>,
    on_accept: F,
) where
    F: Fn(Vec<PathBuf>) + 'static,
{
    let dialog = gtk4::FileChooserNative::new(Some(title), Some(window), action, None, None);
    dialog.set_select_multiple(select_multiple);
    if let Some(name) = suggested_name {
        dialog.set_current_name(name);
    }
    if let Some(f) = filter {
        dialog.set_filter(f);
    }
    let hold: Rc<RefCell<Option<gtk4::FileChooserNative>>> =
        Rc::new(RefCell::new(Some(dialog.clone())));
    dialog.connect_response(move |dlg, resp| {
        if resp == gtk4::ResponseType::Accept {
            let mut paths = Vec::new();
            if select_multiple {
                let files = dlg.files();
                for i in 0..files.n_items() {
                    if let Some(f) = files.item(i).and_downcast::<gtk4::gio::File>() {
                        if let Some(p) = f.path() {
                            paths.push(p);
                        }
                    }
                }
            } else if let Some(p) = dlg.file().and_then(|f| f.path()) {
                paths.push(p);
            }
            on_accept(paths);
        }
        *hold.borrow_mut() = None;
    });
    dialog.show();
}

fn export_playlist_dialog(rc: Rc<RefCell<App>>) {
    let window = rc.borrow().window.clone();
    let save_path = move |path: PathBuf| {
        let app = rc.borrow();
        let idx = app.active_idx();
        let mut entries = Vec::new();
        if app.playlists[idx].id == LIBRARY_PLAYLIST_ID {
            for o in &app.lib_tracks {
                entries.push((PathBuf::from(o.path()), o.artist(), o.title()));
            }
        } else {
            let model = &app.playlists[idx].sort_model;
            for i in 0..model.n_items() {
                if let Some(o) = model.item(i).and_downcast::<TrackObject>() {
                    entries.push((PathBuf::from(o.path()), o.artist(), o.title()));
                }
            }
        }
        let text = muktosur_audio::library::write_m3u8(&entries);
        if let Err(e) = std::fs::write(&path, text) {
            eprintln!("muktosur: export m3u8: {e}");
        }
    };
    #[cfg(feature = "gtk4-modern")]
    {
        let dialog = FileDialog::new();
        dialog.set_title("Export Playlist (m3u8)");
        dialog.set_initial_name(Some("playlist.m3u8"));
        dialog.save(Some(&window), gtk4::gio::Cancellable::NONE, move |result| {
            if let Ok(file) = result {
                if let Some(path) = file.path() {
                    save_path(path);
                }
            }
        });
    }
    #[cfg(not(feature = "gtk4-modern"))]
    show_file_chooser_native(
        "Export Playlist (m3u8)",
        &window,
        gtk4::FileChooserAction::Save,
        false,
        Some("playlist.m3u8"),
        None,
        move |mut paths| {
            if let Some(path) = paths.pop() {
                save_path(path);
            }
        },
    );
}

fn open_files_dialog(rc: Rc<RefCell<App>>) {
    let window = rc.borrow().window.clone();
    let filter = FileFilter::new();
    filter.set_name(Some("Audio"));
    filter.add_mime_type("audio/*");
    for pat in [
        "*.flac", "*.mp3", "*.ogg", "*.opus", "*.wav", "*.m4a", "*.m4b", "*.aac", "*.aif",
        "*.aiff", "*.wv", "*.cue", "*.m3u", "*.m3u8",
    ] {
        filter.add_pattern(pat);
    }
    #[cfg(feature = "gtk4-modern")]
    {
        let dialog = FileDialog::new();
        dialog.set_title("Open Audio Files");
        dialog.set_default_filter(Some(&filter));
        dialog.open_multiple(Some(&window), gtk4::gio::Cancellable::NONE, move |result| {
            if let Ok(files) = result {
                let paths: Vec<PathBuf> = files
                    .iter()
                    .filter_map(|f| f.ok())
                    .filter_map(|f: gtk4::gio::File| f.path())
                    .collect();
                rc.borrow_mut().add_paths_to_active(paths);
            }
        });
    }
    #[cfg(not(feature = "gtk4-modern"))]
    show_file_chooser_native(
        "Open Audio Files",
        &window,
        gtk4::FileChooserAction::Open,
        true,
        None,
        Some(&filter),
        move |paths| rc.borrow_mut().add_paths_to_active(paths),
    );
}

fn open_folder_dialog(rc: Rc<RefCell<App>>) {
    let window = rc.borrow().window.clone();
    #[cfg(feature = "gtk4-modern")]
    {
        let dialog = FileDialog::new();
        dialog.set_title("Open Folder");
        dialog.select_folder(Some(&window), gtk4::gio::Cancellable::NONE, move |result| {
            if let Ok(file) = result {
                if let Some(path) = file.path() {
                    rc.borrow_mut().add_paths_to_active(vec![path]);
                }
            }
        });
    }
    #[cfg(not(feature = "gtk4-modern"))]
    show_file_chooser_native(
        "Open Folder",
        &window,
        gtk4::FileChooserAction::SelectFolder,
        false,
        None,
        None,
        move |paths| {
            if !paths.is_empty() {
                rc.borrow_mut().add_paths_to_active(paths);
            }
        },
    );
}

fn eq_preset(index: u32) -> Vec<EqBand> {
    match index {
        1 => vec![
            EqBand {
                kind: EqBandKind::LowShelf,
                freq_hz: 105.0,
                q: 0.9,
                gain_db: 4.0,
            },
            EqBand::peaking(250.0, 1.0, 2.0),
        ],
        2 => vec![
            EqBand {
                kind: EqBandKind::HighPass,
                freq_hz: 80.0,
                q: std::f64::consts::FRAC_1_SQRT_2,
                gain_db: 0.0,
            },
            EqBand::peaking(2500.0, 1.0, 3.0),
        ],
        3 => vec![
            EqBand {
                kind: EqBandKind::HighShelf,
                freq_hz: 8000.0,
                q: 0.7,
                gain_db: 4.0,
            },
            EqBand::peaking(12000.0, 1.0, 2.0),
        ],
        _ => Vec::new(),
    }
}

fn eq_preset_index(bands: &[EqBand]) -> u32 {
    if bands.is_empty() {
        0
    } else if bands == eq_preset(1) {
        1
    } else if bands == eq_preset(2) {
        2
    } else if bands == eq_preset(3) {
        3
    } else {
        4
    }
}

fn eq_kind_to_index(kind: EqBandKind) -> u32 {
    match kind {
        EqBandKind::Peaking => 0,
        EqBandKind::LowShelf => 1,
        EqBandKind::HighShelf => 2,
        EqBandKind::LowPass => 3,
        EqBandKind::HighPass => 4,
    }
}

fn eq_kind_from_index(idx: u32) -> EqBandKind {
    match idx {
        1 => EqBandKind::LowShelf,
        2 => EqBandKind::HighShelf,
        3 => EqBandKind::LowPass,
        4 => EqBandKind::HighPass,
        _ => EqBandKind::Peaking,
    }
}

fn eq_kind_uses_gain(kind: EqBandKind) -> bool {
    !matches!(kind, EqBandKind::LowPass | EqBandKind::HighPass)
}

const MAX_EQ_BANDS: usize = 64;

fn sanitize_eq_band(b: &EqBand) -> EqBand {
    EqBand {
        kind: b.kind,
        freq_hz: if b.freq_hz.is_finite() {
            b.freq_hz.clamp(10.0, 24_000.0)
        } else {
            1000.0
        },
        q: if b.q.is_finite() {
            b.q.clamp(0.1, 20.0)
        } else {
            std::f64::consts::FRAC_1_SQRT_2
        },
        gain_db: if b.gain_db.is_finite() {
            b.gain_db.clamp(-24.0, 24.0)
        } else {
            0.0
        },
    }
}

fn sanitize_eq_bands(bands: &[EqBand]) -> Vec<EqBand> {
    bands
        .iter()
        .map(sanitize_eq_band)
        .take(MAX_EQ_BANDS)
        .collect()
}

#[derive(Clone)]
struct EqEditor {
    app: Rc<RefCell<App>>,
    rows_box: glib::WeakRef<GtkBox>,
    bands: Rc<RefCell<Vec<EqBand>>>,
    preset_dropdown: glib::WeakRef<DropDown>,
    status_label: glib::WeakRef<Label>,
    updating: Rc<Cell<bool>>,
    col_kind: SizeGroup,
    col_freq: SizeGroup,
    col_q: SizeGroup,
    col_gain: SizeGroup,
    col_remove: SizeGroup,
}

impl EqEditor {
    /// Push current (sanitized) bands to the live player for preview.
    /// Cancel restores the persisted bands (see settings close handler).
    fn preview(&self) {
        let bands = sanitize_eq_bands(&self.bands.borrow());
        if let Ok(app) = self.app.try_borrow() {
            if let Some(p) = &app.player {
                p.set_eq(bands);
            }
        }
    }

    fn sync_preset_dropdown(&self) {
        if let Some(dd) = self.preset_dropdown.upgrade() {
            let idx = eq_preset_index(&self.bands.borrow());
            self.updating.set(true);
            dd.set_selected(idx);
            self.updating.set(false);
        }
    }

    fn set_status(&self, text: &str) {
        if let Some(lbl) = self.status_label.upgrade() {
            lbl.set_text(text);
        }
    }

    fn update_count_status(&self) {
        let count = self.bands.borrow().len();
        let text = match count {
            0 => "Flat (0 bands)".to_string(),
            1 => "1 band".to_string(),
            n => format!("{n} bands"),
        };
        self.set_status(&text);
    }

    fn rebuild(&self) {
        let Some(rows_box) = self.rows_box.upgrade() else {
            return;
        };
        while let Some(child) = rows_box.first_child() {
            // Detach descendants from the column SizeGroups, which hold
            // strong widget refs and would leak every rebuilt row.
            let mut stack = vec![child.clone()];
            while let Some(w) = stack.pop() {
                self.col_kind.remove_widget(&w);
                self.col_freq.remove_widget(&w);
                self.col_q.remove_widget(&w);
                self.col_gain.remove_widget(&w);
                self.col_remove.remove_widget(&w);
                let mut c = w.first_child();
                while let Some(cc) = c {
                    stack.push(cc.clone());
                    c = cc.next_sibling();
                }
            }
            rows_box.remove(&child);
        }
        let snapshot = self.bands.borrow().clone();
        self.update_count_status();
        if snapshot.is_empty() {
            let empty = Label::new(Some(
                "No EQ bands active (Flat). Add a band, choose a preset, or import an AutoEq profile.",
            ));
            empty.add_css_class("dim-label");
            empty.set_wrap(true);
            empty.set_xalign(0.0);
            empty.set_margin_top(10);
            empty.set_margin_bottom(10);
            rows_box.append(&empty);
            return;
        }
        for (idx, band) in snapshot.iter().enumerate() {
            let row = GtkBox::new(Orientation::Horizontal, 8);

            let kind_model = StringList::new(&[
                "Peaking",
                "Low Shelf",
                "High Shelf",
                "Low Pass",
                "High Pass",
            ]);
            let kind_dd = DropDown::new(Some(kind_model), None::<gtk4::Expression>);
            kind_dd.set_selected(eq_kind_to_index(band.kind));
            kind_dd.set_tooltip_text(Some("Filter type (PK / LS / HS / LP / HP)"));
            self.col_kind.add_widget(&kind_dd);

            let freq_spin = SpinButton::with_range(10.0, 24_000.0, 10.0);
            freq_spin.set_increments(10.0, 100.0);
            freq_spin.set_digits(1);
            freq_spin.set_width_chars(7);
            freq_spin.set_value(band.freq_hz.clamp(10.0, 24_000.0));
            freq_spin.set_tooltip_text(Some("Center / cutoff frequency in Hz"));
            self.col_freq.add_widget(&freq_spin);

            let q_spin = SpinButton::with_range(0.1, 20.0, 0.05);
            q_spin.set_increments(0.05, 0.5);
            q_spin.set_digits(2);
            q_spin.set_width_chars(5);
            q_spin.set_value(band.q.clamp(0.1, 20.0));
            q_spin.set_tooltip_text(Some("Filter Q factor"));
            self.col_q.add_widget(&q_spin);

            let gain_box = GtkBox::new(Orientation::Horizontal, 6);
            gain_box.set_hexpand(true);
            let gain_adj =
                Adjustment::new(band.gain_db.clamp(-24.0, 24.0), -24.0, 24.0, 0.5, 2.0, 0.0);
            let gain_scale = Scale::new(Orientation::Horizontal, Some(&gain_adj));
            gain_scale.set_draw_value(false);
            gain_scale.set_hexpand(true);
            gain_scale.add_mark(0.0, gtk4::PositionType::Bottom, None);
            gain_scale.set_tooltip_text(Some("Gain in dB"));
            let gain_spin = SpinButton::new(Some(&gain_adj), 0.5, 1);
            gain_spin.set_width_chars(6);
            let uses_gain = eq_kind_uses_gain(band.kind);
            gain_scale.set_sensitive(uses_gain);
            gain_spin.set_sensitive(uses_gain);
            if !uses_gain {
                gain_box.set_tooltip_text(Some("Low-pass and high-pass filters do not apply gain"));
            }
            gain_box.append(&gain_scale);
            gain_box.append(&gain_spin);
            self.col_gain.add_widget(&gain_box);

            let remove_btn = Button::from_icon_name("list-remove-symbolic");
            remove_btn.add_css_class("flat");
            remove_btn.set_tooltip_text(Some("Remove band"));
            self.col_remove.add_widget(&remove_btn);

            {
                let ed = self.clone();
                let gs = gain_scale.clone();
                let gsp = gain_spin.clone();
                let gb = gain_box.clone();
                kind_dd.connect_selected_notify(move |dd| {
                    let kind = eq_kind_from_index(dd.selected());
                    let has_gain = eq_kind_uses_gain(kind);
                    gs.set_sensitive(has_gain);
                    gsp.set_sensitive(has_gain);
                    gb.set_tooltip_text(if has_gain {
                        None
                    } else {
                        Some("Low-pass and high-pass filters do not apply gain")
                    });
                    if let Some(b) = ed.bands.borrow_mut().get_mut(idx) {
                        b.kind = kind;
                    }
                    ed.preview();
                    ed.sync_preset_dropdown();
                });
            }
            {
                let ed = self.clone();
                freq_spin.connect_value_changed(move |sb| {
                    if let Some(b) = ed.bands.borrow_mut().get_mut(idx) {
                        b.freq_hz = sb.value();
                    }
                    ed.preview();
                    ed.sync_preset_dropdown();
                });
            }
            {
                let ed = self.clone();
                q_spin.connect_value_changed(move |sb| {
                    if let Some(b) = ed.bands.borrow_mut().get_mut(idx) {
                        b.q = sb.value();
                    }
                    ed.preview();
                    ed.sync_preset_dropdown();
                });
            }
            {
                let ed = self.clone();
                gain_adj.connect_value_changed(move |adj| {
                    if let Some(b) = ed.bands.borrow_mut().get_mut(idx) {
                        b.gain_db = adj.value();
                    }
                    ed.preview();
                    ed.sync_preset_dropdown();
                });
            }
            {
                let ed = self.clone();
                remove_btn.connect_clicked(move |_| {
                    {
                        let mut bands = ed.bands.borrow_mut();
                        if idx < bands.len() {
                            bands.remove(idx);
                        }
                    }
                    ed.preview();
                    ed.sync_preset_dropdown();
                    ed.rebuild();
                });
            }

            row.append(&kind_dd);
            row.append(&freq_spin);
            row.append(&q_spin);
            row.append(&gain_box);
            row.append(&remove_btn);
            rows_box.append(&row);
        }
    }
}

fn open_settings(rc: Rc<RefCell<App>>) {
    let (cfg, main_window) = {
        let app = rc.borrow();
        (app.config.clone(), app.window.clone())
    };
    let window = Window::builder()
        .title("Settings")
        .transient_for(&main_window)
        .modal(true)
        .default_width(640)
        .build();

    let dev_entry = Entry::builder()
        .text(&cfg.output_device)
        .placeholder_text("hw:CARD=DAC,DEV=0, pipewire, pulse, or default")
        .build();
    dev_entry.set_tooltip_text(Some(
        "ALSA device (hw:CARD=..., default), native PipeWire (pipewire or pipewire:<node>), or pulse",
    ));
    let exclusive_btn = CheckButton::builder()
        .label("Exclusive mode (bit-perfect; falls back to shared if unavailable)")
        .active(cfg.exclusive)
        .build();
    let fades_btn = CheckButton::builder()
        .label("Click-suppression fades")
        .active(cfg.fades_enabled)
        .build();
    let rg_model = StringList::new(&["Off", "Track", "Album"]);
    let rg_dropdown = DropDown::new(Some(rg_model), None::<gtk4::Expression>);
    rg_dropdown.set_selected(match cfg.rg_mode.as_str() {
        "track" => 1,
        "album" => 2,
        _ => 0,
    });
    let preamp_spin = SpinButton::with_range(-24.0, 24.0, 0.5);
    preamp_spin.set_value(cfg.rg_preamp_db);
    preamp_spin.set_digits(1);
    let vol_spin = SpinButton::with_range(-40.0, 12.0, 0.5);
    vol_spin.set_value(cfg.volume_db);
    vol_spin.set_digits(1);

    let cf_model = StringList::new(&["Off", "Low (-12 dB)", "Medium (-6 dB)", "High (-3 dB)"]);
    let cf_dropdown = DropDown::new(Some(cf_model), None::<gtk4::Expression>);
    cf_dropdown.set_selected(match cfg.crossfeed {
        None => 0,
        Some(c) if (c.feed_db + 12.0).abs() < 0.01 => 1,
        Some(c) if (c.feed_db + 3.0).abs() < 0.01 => 3,
        Some(_) => 2,
    });

    let eq_bands_current = Rc::new(RefCell::new(sanitize_eq_bands(&cfg.eq_bands)));
    let eq_updating = Rc::new(Cell::new(false));
    let eq_model = StringList::new(&[
        "Flat",
        "Bass boost",
        "Vocal presence",
        "Treble sparkle",
        "Custom",
    ]);
    let eq_dropdown = DropDown::new(Some(eq_model), None::<gtk4::Expression>);
    eq_dropdown.set_selected(eq_preset_index(&cfg.eq_bands));

    let eq_status = Label::new(None);
    eq_status.add_css_class("dim-label");
    eq_status.set_hexpand(true);
    eq_status.set_xalign(1.0);

    let eq_rows_box = GtkBox::new(Orientation::Vertical, 6);
    eq_rows_box.set_margin_top(4);
    eq_rows_box.set_margin_bottom(4);
    eq_rows_box.set_margin_start(4);
    eq_rows_box.set_margin_end(4);

    let col_kind = SizeGroup::new(SizeGroupMode::Horizontal);
    let col_freq = SizeGroup::new(SizeGroupMode::Horizontal);
    let col_q = SizeGroup::new(SizeGroupMode::Horizontal);
    let col_gain = SizeGroup::new(SizeGroupMode::Horizontal);
    let col_remove = SizeGroup::new(SizeGroupMode::Horizontal);

    let eq_editor = EqEditor {
        app: rc.clone(),
        rows_box: eq_rows_box.downgrade(),
        bands: eq_bands_current.clone(),
        preset_dropdown: eq_dropdown.downgrade(),
        status_label: eq_status.downgrade(),
        updating: eq_updating.clone(),
        col_kind: col_kind.clone(),
        col_freq: col_freq.clone(),
        col_q: col_q.clone(),
        col_gain: col_gain.clone(),
        col_remove: col_remove.clone(),
    };
    eq_editor.rebuild();

    {
        let ed = eq_editor.clone();
        eq_dropdown.connect_selected_notify(move |dd| {
            if ed.updating.get() {
                return;
            }
            let idx = dd.selected();
            if idx < 4 {
                *ed.bands.borrow_mut() = eq_preset(idx);
                ed.preview();
                ed.rebuild();
            }
        });
    }
    let import_btn = Button::with_label("Import AutoEq…");
    {
        let ed = eq_editor.clone();
        let win = window.clone();
        import_btn.connect_clicked(move |_| {
            let filter = FileFilter::new();
            filter.set_name(Some("AutoEq / EQ profiles (*.txt, *.csv, *.tsv)"));
            filter.add_pattern("*.txt");
            filter.add_pattern("*.csv");
            filter.add_pattern("*.tsv");
            let ed2 = ed.clone();
            let load_path = move |path: PathBuf| match std::fs::read_to_string(&path) {
                Ok(text) => match muktosur_core::dsp::parse_autoeq(&text) {
                    Ok(bands) => {
                        let note = if bands.len() > MAX_EQ_BANDS {
                            Some(format!(
                                "Import contained {} bands; using the first {MAX_EQ_BANDS}.",
                                bands.len()
                            ))
                        } else {
                            None
                        };
                        *ed2.bands.borrow_mut() = sanitize_eq_bands(&bands);
                        ed2.preview();
                        ed2.sync_preset_dropdown();
                        ed2.rebuild();
                        if let Some(note) = note {
                            ed2.set_status(&note);
                        }
                    }
                    Err(e) => {
                        eprintln!("muktosur: AutoEq import: {e}");
                        ed2.set_status(&format!("Import error: {e}"));
                    }
                },
                Err(e) => {
                    eprintln!("muktosur: AutoEq read error: {e}");
                    ed2.set_status(&format!("Read error: {e}"));
                }
            };
            #[cfg(feature = "gtk4-modern")]
            {
                let dialog = FileDialog::new();
                dialog.set_title("Import AutoEq Profile");
                dialog.set_default_filter(Some(&filter));
                dialog.open(Some(&win), gtk4::gio::Cancellable::NONE, move |result| {
                    if let Ok(file) = result {
                        if let Some(path) = file.path() {
                            load_path(path);
                        }
                    }
                });
            }
            #[cfg(not(feature = "gtk4-modern"))]
            show_file_chooser_native(
                "Import AutoEq Profile",
                &win,
                gtk4::FileChooserAction::Open,
                false,
                None,
                Some(&filter),
                move |mut paths| {
                    if let Some(path) = paths.pop() {
                        load_path(path);
                    }
                },
            );
        });
    }
    let add_band_btn = Button::with_label("+ Add band");
    {
        let ed = eq_editor.clone();
        add_band_btn.connect_clicked(move |_| {
            if ed.bands.borrow().len() >= MAX_EQ_BANDS {
                ed.set_status(&format!("Maximum {MAX_EQ_BANDS} bands"));
                return;
            }
            ed.bands
                .borrow_mut()
                .push(EqBand::peaking(1000.0, 1.0, 0.0));
            ed.preview();
            ed.sync_preset_dropdown();
            ed.rebuild();
        });
    }
    let clear_eq_btn = Button::with_label("Reset (Flat)");
    {
        let ed = eq_editor.clone();
        clear_eq_btn.connect_clicked(move |_| {
            ed.bands.borrow_mut().clear();
            ed.preview();
            ed.sync_preset_dropdown();
            ed.rebuild();
        });
    }

    fn settings_row(label: &str, widget: &impl IsA<gtk4::Widget>, label_sg: &SizeGroup) -> GtkBox {
        let b = GtkBox::new(Orientation::Horizontal, 12);
        let l = Label::new(Some(label));
        l.set_xalign(0.0);
        l.set_hexpand(true);
        label_sg.add_widget(&l);
        b.append(&l);
        b.append(widget);
        b
    }

    fn settings_section(title: &str) -> (GtkBox, GtkBox) {
        let outer = GtkBox::new(Orientation::Vertical, 6);
        let hdr = Label::new(Some(title));
        hdr.set_xalign(0.0);
        hdr.add_css_class("section-title");
        let card = GtkBox::new(Orientation::Vertical, 10);
        card.add_css_class("settings-card");
        outer.append(&hdr);
        outer.append(&card);
        (outer, card)
    }

    let label_sg = SizeGroup::new(SizeGroupMode::Horizontal);
    dev_entry.set_hexpand(true);
    rg_dropdown.set_halign(gtk4::Align::End);
    preamp_spin.set_halign(gtk4::Align::End);
    vol_spin.set_halign(gtk4::Align::End);
    cf_dropdown.set_halign(gtk4::Align::End);

    let (out_sec, out_card) = settings_section("Audio Output");
    {
        let b = GtkBox::new(Orientation::Horizontal, 12);
        let l = Label::new(Some("Output device"));
        l.set_xalign(0.0);
        label_sg.add_widget(&l);
        b.append(&l);
        b.append(&dev_entry);
        out_card.append(&b);
    }
    out_card.append(&exclusive_btn);
    out_card.append(&fades_btn);

    let (gain_sec, gain_card) = settings_section("Gain & Crossfeed");
    gain_card.append(&settings_row("ReplayGain", &rg_dropdown, &label_sg));
    gain_card.append(&settings_row("RG preamp (dB)", &preamp_spin, &label_sg));
    gain_card.append(&settings_row("Volume (dB)", &vol_spin, &label_sg));
    gain_card.append(&settings_row("Crossfeed", &cf_dropdown, &label_sg));

    let (eq_sec, eq_card) = settings_section("Parametric EQ");
    {
        let eq_row = GtkBox::new(Orientation::Horizontal, 8);
        let l = Label::new(Some("EQ preset"));
        l.set_xalign(0.0);
        l.set_hexpand(true);
        eq_row.append(&l);
        eq_row.append(&eq_dropdown);
        eq_row.append(&import_btn);
        eq_card.append(&eq_row);
    }
    {
        let header = GtkBox::new(Orientation::Horizontal, 8);
        header.set_margin_start(4);
        header.set_margin_end(4);
        let mk_hdr = |text: &str, sg: &SizeGroup| {
            let lbl = Label::new(Some(text));
            lbl.add_css_class("dim-label");
            lbl.set_xalign(0.0);
            sg.add_widget(&lbl);
            lbl
        };
        let hk = mk_hdr("Type", &col_kind);
        let hf = mk_hdr("Freq (Hz)", &col_freq);
        let hq = mk_hdr("Q", &col_q);
        let hg = mk_hdr("Gain (dB)", &col_gain);
        hg.set_hexpand(true);
        let hr = mk_hdr("", &col_remove);
        header.append(&hk);
        header.append(&hf);
        header.append(&hq);
        header.append(&hg);
        header.append(&hr);
        eq_card.append(&header);

        let eq_scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .min_content_height(130)
            .max_content_height(220)
            .vexpand(true)
            .child(&eq_rows_box)
            .build();
        eq_card.append(&eq_scroll);

        let eq_actions = GtkBox::new(Orientation::Horizontal, 8);
        eq_actions.append(&add_band_btn);
        eq_actions.append(&clear_eq_btn);
        eq_actions.append(&eq_status);
        eq_card.append(&eq_actions);
    }

    // Music Library roots (scanned on demand into the pinned tab).
    let (lib_sec, lib_card) = settings_section("Music Library");
    let roots_local: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(cfg.library_roots.clone()));
    let roots_box = GtkBox::new(Orientation::Vertical, 4);
    rebuild_roots_box(&roots_box, &roots_local);
    lib_card.append(&roots_box);
    let add_root_btn = Button::with_label("Add Folder\u{2026}");
    add_root_btn.set_halign(gtk4::Align::Start);
    {
        let win = window.clone();
        let roots_box2 = roots_box.clone();
        let roots_local2 = roots_local.clone();
        add_root_btn.connect_clicked(move |_| {
            let win_c = win.clone();
            let rb = roots_box2.clone();
            let rl = roots_local2.clone();
            let on_path = move |path: PathBuf| {
                let text = path.to_string_lossy().into_owned();
                {
                    let mut cur = rl.borrow_mut();
                    if !cur.contains(&text) {
                        cur.push(text);
                    }
                }
                rebuild_roots_box(&rb, &rl);
            };
            #[cfg(feature = "gtk4-modern")]
            {
                let dialog = FileDialog::new();
                dialog.set_title("Add Library Folder");
                dialog.select_folder(Some(&win_c), gtk4::gio::Cancellable::NONE, move |result| {
                    if let Ok(file) = result {
                        if let Some(path) = file.path() {
                            on_path(path);
                        }
                    }
                });
            }
            #[cfg(not(feature = "gtk4-modern"))]
            show_file_chooser_native(
                "Add Library Folder",
                &win_c,
                gtk4::FileChooserAction::SelectFolder,
                false,
                None,
                None,
                move |paths| {
                    if let Some(p) = paths.into_iter().next() {
                        on_path(p);
                    }
                },
            );
        });
    }
    lib_card.append(&add_root_btn);

    let vbox = GtkBox::new(Orientation::Vertical, 14);
    vbox.set_margin_top(16);
    vbox.set_margin_bottom(16);
    vbox.set_margin_start(16);
    vbox.set_margin_end(16);
    vbox.append(&out_sec);
    vbox.append(&gain_sec);
    vbox.append(&eq_sec);
    vbox.append(&lib_sec);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    let eq_applied = Rc::new(Cell::new(false));
    let cancel_btn = Button::with_label("Cancel");
    let apply_btn = Button::with_label("Apply");
    apply_btn.add_css_class("suggested-action");
    buttons.append(&cancel_btn);
    buttons.append(&apply_btn);
    vbox.append(&buttons);

    {
        let w = window.clone();
        cancel_btn.connect_clicked(move |_| w.close());
    }
    {
        // Live EQ preview must not leak into the player on Cancel/Escape:
        // restore the persisted bands unless Apply happened.
        let rc3 = rc.clone();
        let applied = eq_applied.clone();
        let ed_close = eq_editor.clone();
        window.connect_close_request(move |_| {
            if !applied.get() {
                if let Ok(app) = rc3.try_borrow() {
                    if let Some(p) = &app.player {
                        p.set_eq(app.config.eq_bands.clone());
                    }
                }
            }
            // Release all SizeGroup strong widget refs to avoid leaking EQ rows.
            for sg in [
                &ed_close.col_kind,
                &ed_close.col_freq,
                &ed_close.col_q,
                &ed_close.col_gain,
                &ed_close.col_remove,
            ] {
                for w in sg.widgets() {
                    sg.remove_widget(&w);
                }
            }
            Propagation::Proceed
        });
    }
    {
        let w = window.clone();
        let key_ctl = EventControllerKey::new();
        key_ctl.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk4::gdk::Key::Escape {
                w.close();
                return Propagation::Stop;
            }
            Propagation::Proceed
        });
        window.add_controller(key_ctl);
    }
    {
        let rc2 = rc.clone();
        let window2 = window.clone();
        let eq_applied2 = eq_applied.clone();
        apply_btn.connect_clicked(move |_| {
            eq_applied2.set(true);
            let mode = match rg_dropdown.selected() {
                1 => ReplayGainMode::Track,
                2 => ReplayGainMode::Album,
                _ => ReplayGainMode::Off,
            };
            let mode_str = match mode {
                ReplayGainMode::Off => "off",
                ReplayGainMode::Track => "track",
                ReplayGainMode::Album => "album",
            };
            let vol = vol_spin.value();
            let mut app = rc2.borrow_mut();
            let new_device = dev_entry.text().to_string();
            let new_exclusive = exclusive_btn.is_active();
            let new_fades = fades_btn.is_active();
            let needs_recreate = app.config.output_device != new_device
                || app.config.exclusive != new_exclusive
                || app.config.fades_enabled != new_fades;
            app.config.output_device = new_device;
            app.config.exclusive = new_exclusive;
            app.config.fades_enabled = new_fades;
            app.config.rg_mode = mode_str.to_string();
            app.config.rg_preamp_db = preamp_spin.value();
            app.config.volume_db = vol;
            let cf_cfg = match cf_dropdown.selected() {
                1 => Some(CrossfeedConfig {
                    feed_db: -12.0,
                    cutoff_hz: 700.0,
                }),
                3 => Some(CrossfeedConfig {
                    feed_db: -3.0,
                    cutoff_hz: 700.0,
                }),
                2 => Some(CrossfeedConfig::medium()),
                _ => None,
            };
            app.config.crossfeed = cf_cfg;
            app.config.eq_bands = sanitize_eq_bands(&eq_bands_current.borrow());
            let old_roots = app.config.library_roots.clone();
            app.config.library_roots = dedupe_strings(&roots_local.borrow());
            if needs_recreate {
                app.hot_swap_player();
            } else if let Some(p) = &app.player {
                p.set_volume_db(vol);
                p.set_replaygain(mode, preamp_spin.value());
                p.set_eq(app.config.eq_bands.clone());
                p.set_crossfeed(cf_cfg);
            }
            app.applying_volume = true;
            app.volume_adj.set_value(vol);
            app.sync_volume_widgets(vol);
            app.applying_volume = false;
            app.dirty = true;
            app.save_config();
            if app.config.library_roots != old_roots {
                app.sync_library_tab(&rc2);
                if !app.config.library_roots.is_empty() {
                    app.scan_library();
                }
            }
            drop(app);
            window2.close();
        });
    }

    let settings_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_height(true)
        .child(&vbox)
        .build();
    window.set_child(Some(&settings_scroll));
    window.present();
}

fn open_rename_playlist_dialog(rc: Rc<RefCell<App>>) {
    let (main_window, idx, current_name) = {
        let app = rc.borrow();
        let idx = app.active_idx();
        if app
            .playlists
            .get(idx)
            .is_some_and(|p| p.id == LIBRARY_PLAYLIST_ID)
        {
            return;
        }
        let name = app
            .playlists
            .get(idx)
            .map(|pl| pl.tab_label.text().to_string())
            .unwrap_or_default();
        (app.window.clone(), idx, name)
    };
    if current_name.is_empty() {
        return;
    }
    let window = Window::builder()
        .title("Rename Playlist")
        .transient_for(&main_window)
        .modal(true)
        .default_width(360)
        .build();
    let entry = Entry::builder().text(&current_name).hexpand(true).build();
    let card = GtkBox::new(Orientation::Vertical, 8);
    card.add_css_class("settings-card");
    let row = GtkBox::new(Orientation::Horizontal, 12);
    let lbl = Label::new(Some("Name"));
    lbl.set_xalign(0.0);
    row.append(&lbl);
    row.append(&entry);
    card.append(&row);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let save_btn = Button::with_label("Rename");
    save_btn.add_css_class("suggested-action");
    buttons.append(&cancel_btn);
    buttons.append(&save_btn);

    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(14);
    vbox.set_margin_bottom(14);
    vbox.set_margin_start(14);
    vbox.set_margin_end(14);
    vbox.append(&card);
    vbox.append(&buttons);

    {
        let w = window.clone();
        cancel_btn.connect_clicked(move |_| w.close());
    }
    {
        let w = window.clone();
        let key_ctl = EventControllerKey::new();
        key_ctl.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk4::gdk::Key::Escape {
                w.close();
                return Propagation::Stop;
            }
            Propagation::Proceed
        });
        window.add_controller(key_ctl);
    }
    {
        let sb = save_btn.clone();
        entry.connect_activate(move |_| sb.emit_clicked());
    }
    {
        let rc2 = rc.clone();
        let w = window.clone();
        save_btn.connect_clicked(move |_| {
            let name = entry.text().trim().to_string();
            if !name.is_empty() {
                let mut app = rc2.borrow_mut();
                if let Some(pl) = app.playlists.get(idx) {
                    pl.tab_label.set_text(&name);
                }
                if let Some(cfg_pl) = app.config.playlists.get_mut(idx) {
                    cfg_pl.name = name;
                }
                app.dirty = true;
            }
            w.close();
        });
    }
    window.set_child(Some(&vbox));
    window.present();
}

/// Confirmation before clearing a playlist (it also stops playback when
/// the cleared playlist is the playing one, and persists within ~1 s).
fn confirm_clear_playlist(rc: Rc<RefCell<App>>) {
    let (main_window, count, name, is_library) = {
        let app = rc.borrow();
        let idx = app.active_idx();
        let pl = app.playlists.get(idx);
        let is_lib = pl.is_some_and(|p| p.id == LIBRARY_PLAYLIST_ID);
        let count = if is_lib {
            app.lib_tracks.len() as u32
        } else {
            pl.map(|p| p.store.n_items()).unwrap_or(0)
        };
        (
            app.window.clone(),
            count,
            pl.map(|p| p.tab_label.text().to_string())
                .unwrap_or_default(),
            is_lib,
        )
    };
    if is_library {
        rc.borrow_mut().scan_library();
        return;
    }
    if count == 0 {
        return;
    }
    let window = Window::builder()
        .title("Clear Playlist")
        .transient_for(&main_window)
        .modal(true)
        .default_width(360)
        .build();
    let label = Label::new(Some(&format!(
        "Remove all {count} tracks from \u{201c}{name}\u{201d}?\n\nThis cannot be undone."
    )));
    label.set_wrap(true);
    label.set_xalign(0.0);
    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(14);
    vbox.set_margin_bottom(14);
    vbox.set_margin_start(14);
    vbox.set_margin_end(14);
    vbox.append(&label);
    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let clear_btn = Button::with_label("Clear Playlist");
    clear_btn.add_css_class("destructive-action");
    buttons.append(&cancel_btn);
    buttons.append(&clear_btn);
    vbox.append(&buttons);
    {
        let w = window.clone();
        cancel_btn.connect_clicked(move |_| w.close());
    }
    {
        let w = window.clone();
        clear_btn.connect_clicked(move |_| {
            rc.borrow_mut().clear_active_playlist();
            w.close();
        });
    }
    {
        let w = window.clone();
        let key_ctl = EventControllerKey::new();
        key_ctl.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk4::gdk::Key::Escape {
                w.close();
                return Propagation::Stop;
            }
            Propagation::Proceed
        });
        window.add_controller(key_ctl);
    }
    window.set_child(Some(&vbox));
    window.present();
}

fn open_tag_editor(rc: Rc<RefCell<App>>) {
    let selected = {
        let app = rc.borrow();
        let idx = app.active_idx();
        app.playlists.get(idx).and_then(|pl| {
            let item = pl.selection.selected_item()?;
            #[cfg(feature = "gtk4-modern")]
            if pl.id == LIBRARY_PLAYLIST_ID {
                return item
                    .downcast::<gtk4::TreeListRow>()
                    .ok()
                    .and_then(|r| r.item())
                    .and_downcast::<LibraryNode>()
                    .and_then(|n| n.track());
            }
            item.downcast::<TrackObject>().ok()
        })
    };
    let Some(track) = selected else {
        return;
    };
    let main_window = rc.borrow().window.clone();
    let path = PathBuf::from(track.path());
    let is_cue = track.cue_start() > 0 || track.cue_end() > 0;
    let is_playing_now = {
        let app = rc.borrow();
        matches!(
            app.player.as_ref().map(|p| p.state()),
            Some(PlayerState::Playing | PlayerState::Seeking)
        ) && app
            .player
            .as_ref()
            .and_then(|p| p.current_index())
            .and_then(|i| app.current_track_object(i))
            .is_some_and(|t| t.path() == track.path())
    };

    let window = Window::builder()
        .title("Edit Track Tags")
        .transient_for(&main_window)
        .modal(true)
        .default_width(440)
        .build();

    let file_label = Label::new(Some(&path.display().to_string()));
    file_label.set_xalign(0.0);
    file_label.add_css_class("dim-label");
    file_label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);

    let title_entry = Entry::builder().text(track.title()).hexpand(true).build();
    let artist_entry = Entry::builder().text(track.artist()).hexpand(true).build();
    let album_entry = Entry::builder().text(track.album()).hexpand(true).build();

    let status_label = Label::new(None);
    status_label.set_xalign(0.0);
    status_label.set_wrap(true);
    status_label.add_css_class("dim-label");
    if is_cue {
        status_label.set_text(
            "CUE segment: tags belong to the whole audio file and cannot be edited per-segment here. Edit the file's own row instead.",
        );
    } else if is_playing_now {
        status_label.set_text("This file is currently playing. Stop playback to edit its tags.");
    }

    let tag_sg = SizeGroup::new(SizeGroupMode::Horizontal);
    let tag_row = |label: &str, entry: &Entry| -> GtkBox {
        let b = GtkBox::new(Orientation::Horizontal, 12);
        let l = Label::new(Some(label));
        l.set_xalign(0.0);
        tag_sg.add_widget(&l);
        b.append(&l);
        b.append(entry);
        b
    };

    let card = GtkBox::new(Orientation::Vertical, 10);
    card.add_css_class("settings-card");
    card.append(&file_label);
    card.append(&tag_row("Title", &title_entry));
    card.append(&tag_row("Artist", &artist_entry));
    card.append(&tag_row("Album", &album_entry));

    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(14);
    vbox.set_margin_bottom(14);
    vbox.set_margin_start(14);
    vbox.set_margin_end(14);
    vbox.append(&card);
    vbox.append(&status_label);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let save_btn = Button::with_label("Save");
    save_btn.add_css_class("suggested-action");
    buttons.append(&cancel_btn);
    buttons.append(&save_btn);
    vbox.append(&buttons);
    if is_cue || is_playing_now {
        save_btn.set_sensitive(false);
        for e in [&title_entry, &artist_entry, &album_entry] {
            e.set_sensitive(false);
        }
    }

    for e in [&title_entry, &artist_entry, &album_entry] {
        let sb = save_btn.clone();
        e.connect_activate(move |_| sb.emit_clicked());
    }

    {
        let w = window.clone();
        cancel_btn.connect_clicked(move |_| w.close());
    }
    {
        let w = window.clone();
        let key_ctl = EventControllerKey::new();
        key_ctl.connect_key_pressed(move |_, keyval, _, _| {
            if keyval == gtk4::gdk::Key::Escape {
                w.close();
                return Propagation::Stop;
            }
            Propagation::Proceed
        });
        window.add_controller(key_ctl);
    }
    {
        let rc2 = rc.clone();
        let te = title_entry.clone();
        let ae = artist_entry.clone();
        let ale = album_entry.clone();
        let sl = status_label.clone();
        let sb = save_btn.clone();
        let path_str = track.path();
        save_btn.connect_clicked(move |_| {
            // Re-check: playback may have started while the dialog was open.
            let playing_now = {
                let app = rc2.borrow();
                matches!(
                    app.player.as_ref().map(|p| p.state()),
                    Some(PlayerState::Playing | PlayerState::Seeking)
                ) && app
                    .player
                    .as_ref()
                    .and_then(|p| p.current_index())
                    .and_then(|i| app.current_track_object(i))
                    .is_some_and(|t| t.path() == path_str.as_str())
            };
            if playing_now {
                sl.set_text("This file is currently playing. Stop playback to edit its tags.");
                return;
            }
            let opt = |s: gtk4::glib::GString| -> Option<String> {
                let t = s.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            };
            let update = TagUpdate {
                title: opt(te.text()),
                artist: opt(ae.text()),
                album: opt(ale.text()),
            };
            // Lofty rewrites can take seconds on large files: write on a
            // worker thread and let the tick report the result back.
            sb.set_sensitive(false);
            te.set_sensitive(false);
            ae.set_sensitive(false);
            ale.set_sensitive(false);
            sl.set_text("Writing tags\u{2026}");
            let tx = rc2.borrow().load_tx.clone();
            let path_clone = path.clone();
            std::thread::spawn(move || {
                let (saved, error) = match write_metadata(&path_clone, &update) {
                    Ok(()) => (Some(update), None),
                    Err(e) => (None, Some(e.to_string())),
                };
                let _ = tx.send(LoadMsg::TagWritten {
                    path: path_clone.to_string_lossy().into_owned(),
                    saved,
                    error,
                });
            });
        });
    }

    {
        let rc2 = rc.clone();
        let ed_path = track.path();
        let ed_path_close = ed_path.clone();
        window.connect_close_request(move |_| {
            if let Ok(mut app) = rc2.try_borrow_mut() {
                if app
                    .tag_editor
                    .as_ref()
                    .is_some_and(|ed| ed.path == ed_path_close)
                {
                    app.tag_editor = None;
                }
            }
            Propagation::Proceed
        });
        rc.borrow_mut().tag_editor = Some(TagEditorWidgets {
            path: ed_path,
            window: window.clone(),
            status: status_label.clone(),
            save_btn: save_btn.clone(),
            entries: vec![
                title_entry.clone(),
                artist_entry.clone(),
                album_entry.clone(),
            ],
        });
    }

    window.set_child(Some(&vbox));
    window.present();
}

pub fn run() {
    let app = Application::builder()
        .application_id("io.github.muktosur.Muktosur")
        .flags(gtk4::gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let ui_slot: Rc<RefCell<Option<Rc<RefCell<App>>>>> = Rc::new(RefCell::new(None));
    {
        let slot = ui_slot.clone();
        app.connect_activate(move |a| {
            let rc = ensure_built(a, &slot);
            rc.borrow().window.present();
        });
    }
    {
        let slot = ui_slot.clone();
        app.connect_open(move |a, files, _| {
            let rc = ensure_built(a, &slot);
            let paths: Vec<PathBuf> = files.iter().filter_map(|f| f.path()).collect();
            rc.borrow_mut().open_external_paths(paths);
            rc.borrow().window.present();
        });
    }
    app.run();
}

fn ensure_built(
    app: &Application,
    slot: &Rc<RefCell<Option<Rc<RefCell<App>>>>>,
) -> Rc<RefCell<App>> {
    if let Some(existing) = slot.borrow().as_ref() {
        return existing.clone();
    }
    let built = build(app);
    *slot.borrow_mut() = Some(built.clone());
    built
}

fn build(app: &Application) -> Rc<RefCell<App>> {
    let provider = gtk4::CssProvider::new();
    #[cfg(feature = "gtk4-modern")]
    provider.load_from_string(CSS);
    #[cfg(not(feature = "gtk4-modern"))]
    #[allow(deprecated)]
    provider.load_from_data(CSS);
    if let Some(display) = gtk4::gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let config = Config::load();

    let window = ApplicationWindow::builder()
        .application(app)
        .title("Muktosur")
        .default_width(config.window_width)
        .default_height(config.window_height)
        .build();

    // Header bar: flat file actions left, centered hero Play/Pause transport,
    // filter + menu + settings right.
    let header = gtk4::HeaderBar::new();
    let open_btn = Button::from_icon_name("document-open-symbolic");
    open_btn.add_css_class("flat");
    open_btn.set_tooltip_text(Some("Open files… (Ctrl+O)"));
    let folder_btn = Button::from_icon_name("folder-open-symbolic");
    folder_btn.add_css_class("flat");
    folder_btn.set_tooltip_text(Some("Open folder…"));
    header.pack_start(&open_btn);
    header.pack_start(&folder_btn);

    let transport = GtkBox::new(Orientation::Horizontal, 4);
    transport.set_valign(gtk4::Align::Center);
    transport.set_margin_start(6);
    transport.set_margin_end(6);
    let prev_btn = Button::from_icon_name("media-skip-backward-symbolic");
    prev_btn.add_css_class("flat");
    prev_btn.add_css_class("circular");
    let play_btn = Button::from_icon_name("media-playback-start-symbolic");
    play_btn.add_css_class("play-hero");
    let next_btn = Button::from_icon_name("media-skip-forward-symbolic");
    next_btn.add_css_class("flat");
    next_btn.add_css_class("circular");
    let stop_btn = Button::from_icon_name("media-playback-stop-symbolic");
    stop_btn.add_css_class("flat");
    stop_btn.add_css_class("circular");
    stop_btn.add_css_class("stop-subtle");
    prev_btn.set_tooltip_text(Some("Previous track"));
    play_btn.set_tooltip_text(Some("Play / pause (Space)"));
    next_btn.set_tooltip_text(Some("Next track"));
    stop_btn.set_tooltip_text(Some("Stop"));
    transport.append(&prev_btn);
    transport.append(&play_btn);
    transport.append(&next_btn);
    transport.append(&stop_btn);
    header.set_title_widget(Some(&transport));

    let search_entry = SearchEntry::new();
    search_entry.set_placeholder_text(Some("Filter…"));
    search_entry.set_size_request(155, -1);

    let primary_menu = gtk4::gio::Menu::new();
    {
        let sec_track = gtk4::gio::Menu::new();
        sec_track.append(Some("Edit Track Tags… (Ctrl+E)"), Some("win.edit-tags"));
        primary_menu.append_section(None, &sec_track);

        let sec_pl = gtk4::gio::Menu::new();
        sec_pl.append(Some("Export Playlist (M3U8)…"), Some("win.export-playlist"));
        sec_pl.append(Some("Rename Playlist…"), Some("win.rename-playlist"));
        sec_pl.append(Some("Clear Playlist"), Some("win.clear-playlist"));
        sec_pl.append(Some("Rescan Library"), Some("win.rescan-library"));
        primary_menu.append_section(None, &sec_pl);
    }
    let menu_btn = MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&primary_menu)
        .tooltip_text("Track & playlist actions")
        .build();
    menu_btn.add_css_class("flat");

    let settings_btn = Button::from_icon_name("preferences-system-symbolic");
    settings_btn.add_css_class("flat");
    settings_btn.set_tooltip_text(Some("Settings"));

    header.pack_end(&menu_btn);
    header.pack_end(&settings_btn);
    header.pack_end(&search_entry);
    window.set_titlebar(Some(&header));

    let vbox = GtkBox::new(Orientation::Vertical, 4);
    vbox.set_margin_top(6);
    vbox.set_margin_bottom(8);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);

    // Now-playing strip: fixed rounded cover frame, title/artist + seek/time, volume + dB reset.
    let strip = GtkBox::new(Orientation::Horizontal, 14);
    strip.add_css_class("nowplaying-strip");

    let cover_fallback = Image::from_icon_name("audio-x-generic-symbolic");
    cover_fallback.set_pixel_size(22);
    cover_fallback.add_css_class("dim-label");
    let cover_pic = gtk4::Picture::new();
    cover_pic.set_size_request(52, 52);
    cover_pic.set_visible(false);
    cover_pic.set_can_shrink(true);
    #[cfg(feature = "gtk4-modern")]
    cover_pic.set_content_fit(gtk4::ContentFit::Cover);
    #[cfg(not(feature = "gtk4-modern"))]
    #[allow(deprecated)]
    cover_pic.set_keep_aspect_ratio(true);
    cover_pic.add_css_class("nowplaying-cover");

    let cover_frame = Overlay::new();
    cover_frame.set_size_request(52, 52);
    cover_frame.set_halign(gtk4::Align::Start);
    cover_frame.set_valign(gtk4::Align::Center);
    cover_frame.set_overflow(Overflow::Hidden);
    cover_frame.add_css_class("nowplaying-cover-frame");
    cover_frame.set_child(Some(&cover_fallback));
    cover_frame.add_overlay(&cover_pic);

    let np_vbox = GtkBox::new(Orientation::Vertical, 1);
    let np_title_label = Label::new(Some("No track loaded"));
    np_title_label.set_xalign(0.0);
    np_title_label.add_css_class("nowplaying-title");
    np_title_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    let np_artist_label = Label::new(None);
    np_artist_label.set_xalign(0.0);
    np_artist_label.add_css_class("nowplaying-artist");
    np_artist_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    np_vbox.append(&np_title_label);
    np_vbox.append(&np_artist_label);

    let elapsed_label = Label::new(Some("0:00"));
    elapsed_label.add_css_class("time-label");
    elapsed_label.add_css_class("dim-label");
    elapsed_label.set_width_chars(4);
    elapsed_label.set_xalign(0.0);

    let seek_adj = Adjustment::new(0.0, 0.0, 0.0, 1.0, 0.0, 0.0);
    let seek_scale = Scale::new(Orientation::Horizontal, Some(&seek_adj));
    seek_scale.set_hexpand(true);
    seek_scale.set_draw_value(false);

    let duration_label = Label::new(Some("0:00"));
    duration_label.add_css_class("time-label");
    duration_label.add_css_class("dim-label");
    duration_label.set_width_chars(4);
    duration_label.set_xalign(1.0);

    let seek_row = GtkBox::new(Orientation::Horizontal, 8);
    seek_row.set_valign(gtk4::Align::Center);
    seek_row.append(&elapsed_label);
    seek_row.append(&seek_scale);
    seek_row.append(&duration_label);

    let strip_mid = GtkBox::new(Orientation::Vertical, 4);
    strip_mid.set_hexpand(true);
    strip_mid.set_valign(gtk4::Align::Center);
    strip_mid.append(&np_vbox);
    strip_mid.append(&seek_row);

    let vol_box = GtkBox::new(Orientation::Horizontal, 4);
    vol_box.set_valign(gtk4::Align::Center);
    let vol_btn = Button::from_icon_name("audio-volume-high-symbolic");
    vol_btn.add_css_class("flat");
    vol_btn.add_css_class("circular");
    vol_btn.set_tooltip_text(Some("Mute / unmute"));
    let volume_adj = Adjustment::new(config.volume_db, -40.0, 12.0, 0.5, 0.0, 0.0);
    let volume_scale = Scale::new(Orientation::Horizontal, Some(&volume_adj));
    volume_scale.set_draw_value(false);
    volume_scale.set_size_request(112, -1);
    let vol_db_btn = Button::with_label(&format_volume_badge(config.volume_db));
    vol_db_btn.add_css_class("flat");
    vol_db_btn.add_css_class("time-label");
    vol_db_btn.add_css_class("dim-label");
    vol_db_btn.add_css_class("vol-badge");
    vol_db_btn.set_tooltip_text(Some("Click to reset volume to 0.0 dB (unity)"));

    vol_box.append(&vol_btn);
    vol_box.append(&volume_scale);
    vol_box.append(&vol_db_btn);

    let mode_box = GtkBox::new(Orientation::Horizontal, 4);
    mode_box.set_valign(gtk4::Align::Center);
    let shuffle_btn = ToggleButton::new();
    shuffle_btn.set_icon_name("media-playlist-shuffle-symbolic");
    shuffle_btn.add_css_class("flat");
    shuffle_btn.set_tooltip_text(Some("Shuffle playback order"));
    let repeat_btn = Button::from_icon_name("media-playlist-repeat-symbolic");
    repeat_btn.add_css_class("flat");
    repeat_btn.set_tooltip_text(Some(
        "Repeat: Off \u{2192} All \u{2192} One (click to cycle)",
    ));
    mode_box.append(&shuffle_btn);
    mode_box.append(&repeat_btn);

    strip.append(&cover_frame);
    strip.append(&strip_mid);
    strip.append(&mode_box);
    strip.append(&vol_box);
    vbox.append(&strip);

    let notebook = Notebook::new();
    notebook.set_hexpand(true);
    notebook.set_vexpand(true);
    vbox.append(&notebook);

    let statusbar = GtkBox::new(Orientation::Horizontal, 8);
    statusbar.add_css_class("statusbar");
    let status_badge = Label::new(Some("IDLE"));
    status_badge.add_css_class("status-pill");
    status_badge.add_css_class("badge-idle");
    let status_state_label = Label::new(Some("Stopped • no track loaded"));
    status_state_label.set_xalign(0.0);
    status_state_label.set_hexpand(true);
    status_state_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    let status_format_label = Label::new(Some("Empty playlist"));
    status_format_label.set_xalign(1.0);
    status_format_label.add_css_class("time-label");
    status_format_label.add_css_class("dim-label");
    statusbar.append(&status_badge);
    statusbar.append(&status_state_label);
    statusbar.append(&status_format_label);
    vbox.append(&statusbar);

    window.set_child(Some(&vbox));

    let player = make_player(&config);
    let player_ref = std::sync::Arc::new(std::sync::Mutex::new(std::sync::Arc::downgrade(&player)));
    let init_lin_vol = if config.volume_db <= -39.9 {
        0.0
    } else {
        db_to_gain_pub(config.volume_db)
    };
    let mpris = MprisHandle::spawn(player_ref.clone(), init_lin_vol);

    let (load_tx, load_rx) = std::sync::mpsc::channel();
    let search_query = Rc::new(RefCell::new(String::new()));

    let state = App {
        window: window.clone(),
        notebook: notebook.clone(),
        playlists: Vec::new(),
        player: Some(player),
        player_ref,
        playing_playlist_id: None,
        playing_track: None,
        pending_autoplay: None,
        config: config.clone(),
        play_btn: play_btn.clone(),
        seek_adj: seek_adj.clone(),
        volume_adj: volume_adj.clone(),
        vol_btn: vol_btn.clone(),
        vol_db_btn: vol_db_btn.clone(),
        pre_mute_volume_db: None,
        status_badge: status_badge.clone(),
        status_state_label: status_state_label.clone(),
        status_format_label: status_format_label.clone(),
        elapsed_label: elapsed_label.clone(),
        duration_label: duration_label.clone(),
        np_title_label: np_title_label.clone(),
        np_artist_label: np_artist_label.clone(),
        search_query: search_query.clone(),
        load_tx,
        load_rx,
        mpris,
        user_seeking: false,
        applying_volume: false,
        dirty: false,
        last_save: Instant::now(),
        last_index: None,
        mpris_index: None,
        mpris_repeat: RepeatMode::Off,
        mpris_shuffle: false,
        shuffle_btn: shuffle_btn.clone(),
        repeat_btn: repeat_btn.clone(),
        last_state: PlayerState::Stopped,
        next_playlist_id: 0,
        cover_pic: cover_pic.clone(),
        cover_gen: 0,
        startup_cued: false,
        tag_editor: None,
        summary_cache: None,
        lib_tracks: Vec::new(),
        lib_autoexpand: false,
        last_badge_kind: None,
    };
    state.sync_volume_widgets(config.volume_db);
    let rc = Rc::new(RefCell::new(state));

    // Initial playlists from config.
    {
        let mut app = rc.borrow_mut();
        let saved = if config.playlists.is_empty() {
            // Keep config as the source of truth: register the synthetic
            // playlist there too, or tracks added this session would not
            // persist.
            app.config.playlists.push(PlaylistData {
                name: "Playlist 1".to_string(),
                paths: Vec::new(),
            });
            app.config.playlists.clone()
        } else {
            config.playlists.clone()
        };
        for (i, pl) in saved.iter().enumerate() {
            // The persisted Library placeholder (index 0, no paths) backs
            // the pinned tab; roots are scanned separately below.
            let is_lib_placeholder = i == 0
                && pl.paths.is_empty()
                && pl.name == "Library"
                && !app.config.library_roots.is_empty();
            let idx = if is_lib_placeholder {
                app.add_library_playlist(&rc.clone(), pl.name.clone())
            } else {
                app.add_playlist(&rc.clone(), pl.name.clone())
            };
            if !pl.paths.is_empty() && !is_lib_placeholder {
                let paths: Vec<PathBuf> = pl.paths.iter().map(PathBuf::from).collect();
                app.spawn_loader(idx, paths);
            }
        }
        app.sync_library_tab(&rc.clone());
        if app.library_index().is_some() {
            app.scan_library();
        }
        let active = app
            .config
            .active_playlist
            .min(app.playlists.len().saturating_sub(1));
        app.notebook.set_current_page(Some(active as u32));
        if let Some(pl) = app.config.playlists.get(active) {
            // CUE/M3U entries expand asynchronously in the loader; the
            // tick handler cues the queue from the store once loaded.
            let first_is_playlist_file = pl
                .paths
                .first()
                .map(|p| {
                    let e = Path::new(p)
                        .extension()
                        .map(|e| e.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    matches!(e.as_str(), "cue" | "m3u" | "m3u8")
                })
                .unwrap_or(false);
            if !pl.paths.is_empty() && !first_is_playlist_file {
                let paths: Vec<PathBuf> = pl.paths.iter().map(PathBuf::from).collect();
                app.playing_playlist_id = Some(app.playlists[active].id);
                if let Some(player) = &app.player {
                    player.load_queue(paths, 0);
                }
                app.startup_cued = true;
            }
        }
    }

    {
        let rc2 = rc.clone();
        notebook.connect_switch_page(move |_, _, _| {
            if let Ok(mut app) = rc2.try_borrow_mut() {
                app.dirty = true;
            }
        });
    }

    // "+" tab button in the notebook action area.
    {
        let plus = Button::with_label("+");
        plus.add_css_class("flat");
        plus.set_tooltip_text(Some("New playlist tab"));
        let rc2 = rc.clone();
        plus.connect_clicked(move |_| {
            let mut app = rc2.borrow_mut();
            let n = app.playlists.len() + 1;
            let name = format!("Playlist {n}");
            let idx = app.add_playlist(&rc2.clone(), name.clone());
            app.config.playlists.push(PlaylistData {
                name,
                paths: Vec::new(),
            });
            app.notebook.set_current_page(Some(idx as u32));
            app.dirty = true;
        });
        notebook.set_action_widget(&plus, gtk4::PackType::End);
    }

    // Window actions for HeaderBar menu and row context menu.
    {
        let add_win_action = |name: &str, cb: Box<dyn Fn()>| {
            let action = gtk4::gio::SimpleAction::new(name, None);
            action.connect_activate(move |_, _| cb());
            window.add_action(&action);
        };
        {
            let rc2 = rc.clone();
            add_win_action("edit-tags", Box::new(move || open_tag_editor(rc2.clone())));
        }
        {
            let rc2 = rc.clone();
            add_win_action(
                "export-playlist",
                Box::new(move || export_playlist_dialog(rc2.clone())),
            );
        }
        {
            let rc2 = rc.clone();
            add_win_action(
                "rename-playlist",
                Box::new(move || open_rename_playlist_dialog(rc2.clone())),
            );
        }
        {
            let rc2 = rc.clone();
            add_win_action(
                "clear-playlist",
                Box::new(move || confirm_clear_playlist(rc2.clone())),
            );
        }
        {
            let rc2 = rc.clone();
            add_win_action(
                "rescan-library",
                Box::new(move || rc2.borrow_mut().scan_library()),
            );
        }
        {
            let rc2 = rc.clone();
            add_win_action(
                "play-selected",
                Box::new(move || rc2.borrow_mut().play_selected_in_active()),
            );
        }
        {
            let rc2 = rc.clone();
            add_win_action(
                "queue-next",
                Box::new(move || rc2.borrow_mut().queue_selected_next()),
            );
        }
        {
            let rc2 = rc.clone();
            add_win_action(
                "remove-selected",
                Box::new(move || rc2.borrow_mut().remove_selected()),
            );
        }
    }

    // Toolbar wiring.
    {
        let rc2 = rc.clone();
        open_btn.connect_clicked(move |_| open_files_dialog(rc2.clone()));
    }
    {
        let rc2 = rc.clone();
        folder_btn.connect_clicked(move |_| open_folder_dialog(rc2.clone()));
    }
    {
        let rc2 = rc.clone();
        play_btn.connect_clicked(move |_| rc2.borrow_mut().toggle_play());
    }
    {
        let rc2 = rc.clone();
        stop_btn.connect_clicked(move |_| {
            let mut app = rc2.borrow_mut();
            if let Some(p) = &app.player {
                p.stop();
            }
            app.set_playing_track(None, false);
        });
    }
    {
        let rc2 = rc.clone();
        prev_btn.connect_clicked(move |_| {
            if let Some(p) = &rc2.borrow().player {
                p.prev();
            }
        });
    }
    {
        let rc2 = rc.clone();
        next_btn.connect_clicked(move |_| {
            if let Some(p) = &rc2.borrow().player {
                p.next();
            }
        });
    }
    {
        let rc2 = rc.clone();
        settings_btn.connect_clicked(move |_| open_settings(rc2.clone()));
    }
    {
        let rc2 = rc.clone();
        vol_btn.connect_clicked(move |_| rc2.borrow_mut().toggle_mute());
    }
    {
        let rc2 = rc.clone();
        shuffle_btn.connect_toggled(move |b| {
            if let Ok(app) = rc2.try_borrow() {
                if let Some(p) = &app.player {
                    p.set_shuffle(b.is_active());
                }
            }
        });
    }
    {
        let rc2 = rc.clone();
        repeat_btn.connect_clicked(move |_| {
            if let Ok(app) = rc2.try_borrow() {
                if let Some(p) = &app.player {
                    let next = match p.repeat_mode() {
                        RepeatMode::Off => RepeatMode::All,
                        RepeatMode::All => RepeatMode::One,
                        RepeatMode::One => RepeatMode::Off,
                    };
                    p.set_repeat(next);
                }
            }
        });
    }
    {
        let adj = volume_adj.clone();
        vol_db_btn.connect_clicked(move |_| adj.set_value(0.0));
    }
    {
        // Seek drag detection via button press/release on the scale
        // (GtkScale has no drag-begin signal in gtk4-rs).
        let click = gtk4::GestureClick::new();
        {
            let rc2 = rc.clone();
            click.connect_pressed(move |_, _, _, _| {
                rc2.borrow_mut().user_seeking = true;
            });
        }
        {
            let rc2 = rc.clone();
            let adj = seek_adj.clone();
            click.connect_released(move |_, _, _, _| {
                let frames = adj.value() as u64;
                let mut app = rc2.borrow_mut();
                app.user_seeking = false;
                app.on_seek_committed(frames);
            });
        }
        seek_scale.add_controller(click);
    }
    {
        let rc2 = rc.clone();
        volume_adj.connect_value_changed(move |adj| {
            // `set_value` from toggle_mute / Settings Apply fires this
            // synchronously while a `borrow_mut` is already live; a plain
            // `borrow_mut` here panics (and aborts across the callback).
            // Bail out — those callers apply the volume themselves.
            let Ok(mut app) = rc2.try_borrow_mut() else {
                return;
            };
            if app.applying_volume {
                return;
            }
            let db = adj.value();
            app.apply_volume(db);
        });
    }
    {
        let rc2 = rc.clone();
        search_entry.connect_search_changed(move |entry| {
            let text = entry.text().to_string();
            let app = rc2.borrow();
            *app.search_query.borrow_mut() = text;
            for pl in &app.playlists {
                pl.filter.changed(FilterChange::Different);
            }
        });
    }

    // Keyboard: Space toggle, Delete removes row, Ctrl+O opens, Ctrl+E edits tags.
    {
        let rc2 = rc.clone();
        let key_ctl = EventControllerKey::new();
        key_ctl.connect_key_pressed(move |_, keyval, _keycode, modifiers| {
            let app = rc2.borrow();
            // Don't steal keys from text entries.
            if let Some(focus) = gtk4::prelude::GtkWindowExt::focus(&app.window) {
                if focus.downcast_ref::<Entry>().is_some()
                    || focus.downcast_ref::<SearchEntry>().is_some()
                    || focus.downcast_ref::<SpinButton>().is_some()
                {
                    return Propagation::Proceed;
                }
            }
            drop(app);
            use gtk4::gdk::Key;
            if keyval == Key::space {
                rc2.borrow_mut().toggle_play();
                return Propagation::Stop;
            }
            if keyval == Key::Delete || keyval == Key::BackSpace {
                rc2.borrow_mut().remove_selected();
                return Propagation::Stop;
            }
            if modifiers.contains(gtk4::gdk::ModifierType::CONTROL_MASK) && keyval == Key::o {
                open_files_dialog(rc2.clone());
                return Propagation::Stop;
            }
            if modifiers.contains(gtk4::gdk::ModifierType::CONTROL_MASK) && keyval == Key::e {
                open_tag_editor(rc2.clone());
                return Propagation::Stop;
            }
            Propagation::Proceed
        });
        window.add_controller(key_ctl);
    }

    // Save and shut down the audio engine on close.
    {
        let rc2 = rc.clone();
        window.connect_close_request(move |_| {
            let mut app = rc2.borrow_mut();
            app.save_config();
            for pl in &app.playlists {
                pl.row_popover.unparent();
            }
            app.player = None;
            Propagation::Proceed
        });
    }

    // 100 ms tick: loaders, transport state, seek/status, MPRIS sync.
    {
        let rc2 = rc.clone();
        glib::timeout_add_local(Duration::from_millis(100), move || {
            rc2.borrow_mut().tick();
            gtk4::glib::ControlFlow::Continue
        });
    }

    window.present();
    rc
}

fn db_to_gain_pub(db: f64) -> f64 {
    muktosur_core::dsp::db_to_gain(db)
}

fn format_sample_rate_khz(rate: u32) -> String {
    if rate >= 1000 && rate.is_multiple_of(1000) {
        format!("{} kHz", rate / 1000)
    } else if rate >= 1000 && rate.is_multiple_of(100) {
        format!("{:.1} kHz", rate as f64 / 1000.0)
    } else {
        format!("{rate} Hz")
    }
}

fn format_volume_badge(db: f64) -> String {
    if db <= -39.9 {
        "Muted".to_string()
    } else if db.abs() < 0.05 {
        "0.0 dB".to_string()
    } else {
        format!("{db:+.1} dB")
    }
}

fn classify_status_badge(
    hw_path: bool,
    dsp_off: bool,
    out_rate: u32,
    src_rate: u32,
) -> (&'static str, StatusBadgeKind) {
    if hw_path && dsp_off && (out_rate == 0 || out_rate == src_rate) {
        ("BIT-PERFECT", StatusBadgeKind::BitPerfect)
    } else if out_rate != 0 && out_rate != src_rate {
        ("RESAMPLED", StatusBadgeKind::Warning)
    } else if !hw_path {
        ("SHARED", StatusBadgeKind::Warning)
    } else {
        ("DSP ACTIVE", StatusBadgeKind::DspActive)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_strings_trims_and_dedupes() {
        assert_eq!(
            dedupe_strings(&[
                "/music".to_string(),
                " /music ".to_string(),
                String::new(),
                "/tunes".to_string(),
                "/music".to_string(),
            ]),
            vec!["/music".to_string(), "/tunes".to_string()]
        );
    }

    #[test]
    fn collect_library_paths_dedupes_overlapping_roots() {
        let base = std::env::temp_dir().join(format!(
            "muktosur-lib-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let sub = base.join("album");
        std::fs::create_dir_all(&sub).unwrap();
        for name in ["a.mp3", "b.flac", "notes.txt"] {
            std::fs::write(sub.join(name), b"x").unwrap();
        }
        std::fs::write(base.join("top.wav"), b"x").unwrap();
        let roots = vec![
            base.to_string_lossy().into_owned(),
            sub.to_string_lossy().into_owned(),
        ];
        let paths = collect_library_paths(&roots);
        assert_eq!(paths.len(), 3, "overlapping roots must not double-list");
        assert!(paths.contains(&sub.join("a.mp3")));
        assert!(paths.contains(&sub.join("b.flac")));
        assert!(paths.contains(&base.join("top.wav")));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn eq_preset_index_matches_builtins_and_custom() {
        assert_eq!(eq_preset_index(&[]), 0);
        for idx in 1..=3 {
            assert_eq!(eq_preset_index(&eq_preset(idx)), idx);
        }
        assert_eq!(eq_preset_index(&[EqBand::peaking(1000.0, 1.0, 3.0)]), 4);
    }

    #[test]
    fn eq_kind_roundtrips_and_gain_flag() {
        for kind in [
            EqBandKind::Peaking,
            EqBandKind::LowShelf,
            EqBandKind::HighShelf,
            EqBandKind::LowPass,
            EqBandKind::HighPass,
        ] {
            assert_eq!(eq_kind_from_index(eq_kind_to_index(kind)), kind);
        }
        assert!(eq_kind_uses_gain(EqBandKind::Peaking));
        assert!(eq_kind_uses_gain(EqBandKind::LowShelf));
        assert!(eq_kind_uses_gain(EqBandKind::HighShelf));
        assert!(!eq_kind_uses_gain(EqBandKind::LowPass));
        assert!(!eq_kind_uses_gain(EqBandKind::HighPass));
    }

    #[test]
    fn formatters_and_status_badges_match_expected() {
        assert_eq!(format_sample_rate_khz(44_100), "44.1 kHz");
        assert_eq!(format_sample_rate_khz(48_000), "48 kHz");
        assert_eq!(format_sample_rate_khz(96_000), "96 kHz");
        assert_eq!(format_sample_rate_khz(22_050), "22050 Hz");

        assert_eq!(format_volume_badge(-40.0), "Muted");
        assert_eq!(format_volume_badge(0.0), "0.0 dB");
        assert_eq!(format_volume_badge(-6.5), "-6.5 dB");
        assert_volume_plus();
    }

    fn assert_volume_plus() {
        assert_eq!(format_volume_badge(3.0), "+3.0 dB");
        assert_eq!(
            classify_status_badge(true, true, 44_100, 44_100),
            ("BIT-PERFECT", StatusBadgeKind::BitPerfect)
        );
        assert_eq!(
            classify_status_badge(true, true, 48_000, 44_100),
            ("RESAMPLED", StatusBadgeKind::Warning)
        );
        assert_eq!(
            classify_status_badge(false, true, 48_000, 48_000),
            ("SHARED", StatusBadgeKind::Warning)
        );
        assert_eq!(
            classify_status_badge(true, false, 96_000, 96_000),
            ("DSP ACTIVE", StatusBadgeKind::DspActive)
        );
    }

    #[cfg(unix)]
    #[test]
    fn collect_audio_files_handles_symlink_cycle() {
        let dir = std::env::temp_dir().join(format!(
            "muktosur-gui-cycle-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.flac");
        std::fs::write(&file, b"").unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();
        let found = collect_audio_files(&dir);
        assert_eq!(found, vec![file]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
