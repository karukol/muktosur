//! GTK4 interface (Phase 4 MVP): playlist tabs, transport, seek/volume,
//! signal-path status bar, drag-and-drop, settings, MPRIS sync.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::glib::{self, Propagation};
use gtk4::prelude::*;
use gtk4::{
    Adjustment, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, ColumnView,
    ColumnViewColumn, CustomFilter, CustomSorter, DropDown, Entry, EventControllerKey, FileDialog,
    FileFilter, FilterChange, FilterListModel, Label, ListScrollFlags, Notebook, Orientation,
    PolicyType, Scale, ScrolledWindow, SearchEntry, SignalListItemFactory, SingleSelection,
    SizeGroup, SizeGroupMode, SortListModel, SpinButton, StringList, Window,
};
use muktosur_audio::decode::read_metadata;
use muktosur_audio::engine::{Player, PlayerConfig, PlayerState};
use muktosur_audio::output::DualOutputFactory;
use muktosur_core::dsp::{CrossfeedConfig, EqBand, EqBandKind, ReplayGainMode};
use muktosur_core::StreamInfo;

use crate::config::{Config, PlaylistData};
use crate::mpris::MprisHandle;
use crate::track_object::{format_time, TrackData, TrackObject};

const CSS: &str = r#"
@define-color accent #14b8a6;
headerbar { border-bottom: 1px solid alpha(currentColor, 0.12); }
button { border-radius: 9px; padding: 5px 10px; }
button.suggested-action { background: @accent; color: #ffffff; border-radius: 11px; padding: 6px 14px; }
button.suggested-action:hover { background: shade(@accent, 0.9); }
/* Window controls keep native compact circles so the minimize /
   maximize / restore glyphs stay visually distinct. */
windowcontrols button { padding: 0; min-width: 28px; min-height: 28px; border-radius: 999px; }
entry, searchentry { border-radius: 9px; }
.nowplaying-strip { border-bottom: 1px solid alpha(currentColor, 0.08); padding-bottom: 8px; }
.nowplaying-title { font-weight: 700; font-size: 1.02em; }
.nowplaying-artist { opacity: 0.65; font-size: 0.9em; }
.nowplaying-cover { border-radius: 9px; }
.time-label { font-variant-numeric: tabular-nums; }
.statusbar { opacity: 0.75; font-size: 0.85em; border-top: 1px solid alpha(currentColor, 0.08); padding-top: 4px; }
scale trough { border-radius: 999px; min-height: 4px; }
scale slider { min-width: 13px; min-height: 13px; border-radius: 999px; }
notebook > header tab { border-radius: 8px 8px 0 0; padding: 4px 10px; margin: 2px 2px 0 2px; }
notebook > header tab:checked { background: alpha(currentColor, 0.08); }
/* Tab close buttons: flat ghosts instead of boxed mini-buttons. */
notebook > header tab button { background: transparent; border: none; box-shadow: none; padding: 1px 5px; min-width: 10px; min-height: 10px; border-radius: 6px; }
notebook > header tab button:hover { background: alpha(currentColor, 0.14); }
/* Playlist rows: accent-tinted selection, subtle hover. */
columnview row:hover { background: alpha(currentColor, 0.05); }
columnview row:selected { background: alpha(@accent, 0.16); }
columnview row:selected:focus { background: alpha(@accent, 0.22); }
/* Column headers: quieter, semibold. */
columnview > headerbar button { font-weight: 600; opacity: 0.8; }
/* Slim pill scrollbars. */
scrollbar slider { border-radius: 999px; min-width: 8px; min-height: 8px; }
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
    },
    Cover {
        generation: u64,
        data: Option<Vec<u8>>,
    },
}

struct Playlist {
    id: u64,
    store: gtk4::gio::ListStore,
    filter: CustomFilter,
    sort_model: SortListModel,
    filter_model: FilterListModel,
    selection: SingleSelection,
    view: ColumnView,
    generation: u64,
}

struct App {
    window: ApplicationWindow,
    notebook: Notebook,
    playlists: Vec<Playlist>,
    player: Option<ArcPlayer>,
    player_ref: std::sync::Arc<std::sync::Mutex<std::sync::Weak<Player>>>,
    playing_playlist_id: Option<u64>,
    playing_track: Option<TrackObject>,
    pending_autoplay: Option<(u64, usize)>,
    config: Config,
    play_btn: Button,
    seek_adj: Adjustment,
    volume_adj: Adjustment,
    status_label: Label,
    time_label: Label,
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
    last_state: PlayerState,
    next_playlist_id: u64,
    cover_pic: gtk4::Picture,
    cover_gen: u64,
    startup_cued: bool,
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
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                paths.sort();
                for p in paths {
                    if p.is_dir() {
                        stack.push(p);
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
        let mut end = cue_file
            .tracks
            .get(i + 1)
            .map(|n| to_samples(n.start_cd_frames))
            .unwrap_or(file_duration);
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
                    .or_else(|| sheet.album_artist.clone())
                    .or_else(|| meta_artist.clone())
                    .unwrap_or_default(),
                album: sheet
                    .album_title
                    .clone()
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

fn label_factory(property: &'static str) -> SignalListItemFactory {
    let factory = SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let label = Label::new(None);
        if property == "duration-text" {
            label.set_xalign(1.0);
            label.add_css_class("time-label");
        } else {
            label.set_xalign(0.0);
        }
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        item.set_child(Some(&label));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        if let Some(label) = item.child().and_downcast::<Label>() {
            if let Some(obj) = item.item().and_downcast::<TrackObject>() {
                label.set_text(&obj.property::<String>(property));
            }
        }
    });
    factory
}

impl App {
    fn active_idx(&self) -> usize {
        let page = self.notebook.current_page().unwrap_or(0) as usize;
        page.min(self.playlists.len().saturating_sub(1))
    }

    fn playlist_index_by_id(&self, id: u64) -> Option<usize> {
        self.playlists.iter().position(|p| p.id == id)
    }

    fn add_playlist(&mut self, rc: &Rc<RefCell<App>>, name: String) -> usize {
        let id = self.next_playlist_id;
        self.next_playlist_id += 1;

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
        for (title, prop) in [
            ("Title", "title"),
            ("Artist", "artist"),
            ("Album", "album"),
            ("Duration", "duration-text"),
        ] {
            let col = ColumnViewColumn::new(Some(title), Some(label_factory(prop)));
            col.set_resizable(true);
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
        let scrolled = ScrolledWindow::builder()
            .child(&view)
            .hexpand(true)
            .vexpand(true)
            .build();

        // Row activation -> play from this playlist.
        {
            let rc = rc.clone();
            view.connect_activate(move |_, position| {
                rc.borrow_mut().play_track_at(id, position);
            });
        }
        // Drag & drop audio files/folders onto this playlist.
        {
            let rc = rc.clone();
            let target =
                gtk4::DropTarget::new(gtk4::gio::File::static_type(), gtk4::gdk::DragAction::COPY);
            target.connect_drop(move |_, value, _, _| {
                if let Ok(file) = value.get::<gtk4::gio::File>() {
                    if let Some(path) = file.path() {
                        let paths = collect_audio_files(&path);
                        if paths.is_empty() {
                            return false;
                        }
                        rc.borrow_mut().add_paths_to_playlist_id(id, paths);
                        return true;
                    }
                }
                false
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
        self.notebook.append_page(&scrolled, Some(&tab_box));
        self.playlists.push(Playlist {
            id,
            store,
            filter,
            sort_model,
            filter_model,
            selection,
            view,
            generation: 0,
        });
        idx
    }

    fn close_playlist_by_id(&mut self, id: u64) {
        if self.playlists.len() <= 1 {
            return;
        }
        if let Some(idx) = self.playlist_index_by_id(id) {
            if self.playing_playlist_id == Some(id) {
                self.playing_playlist_id = None;
                self.playing_track = None;
                self.mpris_index = None;
                self.last_index = None;
                if let Some(p) = &self.player {
                    p.stop();
                }
            }
            self.notebook.remove_page(Some(idx as u32));
            self.playlists.remove(idx);
            if idx < self.config.playlists.len() {
                self.config.playlists.remove(idx);
            }
            self.dirty = true;
        }
    }

    fn add_paths_to_playlist_id(&mut self, playlist_id: u64, paths: Vec<PathBuf>) {
        let Some(idx) = self.playlist_index_by_id(playlist_id) else {
            return;
        };
        self.add_paths_to_playlist(idx, paths);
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
        let idx = self.active_idx();
        let pid = self.playlists[idx].id;
        let start_idx = self.playlists[idx].store.n_items() as usize;
        self.pending_autoplay = Some((pid, start_idx));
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
        let tx = self.load_tx.clone();
        std::thread::spawn(move || {
            let mut covered: std::collections::HashSet<PathBuf> = Default::default();
            // Pre-scan CUE sheets so their target audio files are covered
            // regardless of alphabetical ordering in `paths`.
            let mut cue_sheets = std::collections::HashMap::new();
            for p in &paths {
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
                let ext = p
                    .extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if ext == "cue" {
                    if let Some(sheet) = cue_sheets.get(p) {
                        let dir = p.parent().map(|d| d.to_path_buf()).unwrap_or_default();
                        for cue_file in &sheet.files {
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
            let _ = tx.send(LoadMsg::Done { playlist_id });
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
        self.playing_track = Some(obj);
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
                        self.playing_track = self.playlists[idx]
                            .sort_model
                            .item(start as u32)
                            .and_downcast::<TrackObject>();
                        self.mpris_index = None;
                        player.play_queue_items(items, start);
                    }
                }
            }
        }
    }

    fn store_queue_items(&self, idx: usize) -> Vec<muktosur_audio::engine::QueueItem> {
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
        let obj = pl.filter_model.item(pos).and_downcast::<TrackObject>()?;
        Self::list_index_for_object(&pl.sort_model, &obj)
    }

    fn current_track_object(&self, full_index: usize) -> Option<TrackObject> {
        let idx = self.playing_playlist_idx()?;
        self.playlists[idx]
            .sort_model
            .item(full_index as u32)
            .and_downcast::<TrackObject>()
    }

    fn status_text(&self, state: PlayerState, info: Option<StreamInfo>) -> String {
        let state_str = match state {
            PlayerState::Stopped => "Stopped",
            PlayerState::Playing => "Playing",
            PlayerState::Paused => "Paused",
            PlayerState::Seeking => "Seeking",
            PlayerState::Ended => "Ended",
        };
        if state == PlayerState::Stopped {
            if let Some(err) = self.player.as_ref().and_then(|p| p.last_error()) {
                return format!("Stopped • Error: {err}");
            }
        }
        let Some(info) = info else {
            return format!("{state_str} • no track loaded");
        };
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
        let mode = if hw_path && dsp_off && (out_rate == 0 || out_rate == info.sample_rate) {
            "bit-perfect"
        } else if out_rate != 0 && out_rate != info.sample_rate {
            "resampled"
        } else if !hw_path {
            "shared (not bit-perfect)"
        } else {
            "DSP active"
        };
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
                Some("PulseAudio") if self.config.exclusive => {
                    "PulseAudio (fallback)".to_string()
                }
                Some(b) => b.to_string(),
                None => "shared".to_string(),
            }
        } else if self.config.output_device == "default" {
            "ALSA default".to_string()
        } else {
            self.config.output_device.clone()
        };
        format!(
            "{state_str} • {device} • {} Hz / {}-bit • {} ch • ({mode})",
            info.sample_rate, info.bits_per_sample, info.channels
        )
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
                    if let Some(idx) = self.playlist_index_by_id(playlist_id) {
                        if self.playlists[idx].generation == generation {
                            self.playlists[idx].store.append(&TrackObject::new(&data));
                            tracks_added += 1;
                        }
                    }
                }
                Ok(LoadMsg::Done { playlist_id }) => {
                    self.dirty = true;
                    if let Some((pid, start_idx)) = self.pending_autoplay {
                        if pid == playlist_id {
                            self.pending_autoplay = None;
                            if let Some(idx) = self.playlist_index_by_id(pid) {
                                let items = self.store_queue_items(idx);
                                if start_idx < items.len() {
                                    self.playing_playlist_id = Some(pid);
                                    self.playing_track = self.playlists[idx]
                                        .sort_model
                                        .item(start_idx as u32)
                                        .and_downcast::<TrackObject>();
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
                                self.playing_track = self.playlists[active]
                                    .sort_model
                                    .item(0)
                                    .and_downcast::<TrackObject>();
                                if let Some(p) = &self.player {
                                    p.load_queue_items(items, 0);
                                }
                                self.startup_cued = true;
                            }
                        }
                    }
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

        if let Some(player) = self.player.clone() {
            let state = player.state();
            let pos = player.position_frames();
            let cur_idx = player.current_index();
            let info = player.current_info();

            let want_icon = if matches!(state, PlayerState::Playing | PlayerState::Seeking) {
                "media-playback-pause-symbolic"
            } else {
                "media-playback-start-symbolic"
            };
            if self.play_btn.icon_name().as_deref() != Some(want_icon) {
                self.play_btn.set_icon_name(want_icon);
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
            self.time_label.set_text(&format!(
                "{} / {}",
                format_time(pos_rel, rate),
                format_time(dur_frames, rate)
            ));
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
            let status = self.status_text(state, info);
            if self.status_label.text() != status.as_str() {
                self.status_label.set_text(&status);
            }
            if let Some(m) = &self.mpris {
                if matches!(state, PlayerState::Playing | PlayerState::Seeking) {
                    m.set_position(pos_rel, rate);
                }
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
                        self.playing_track = Some(t.clone());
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

    fn select_current_row(&mut self, full_index: usize) {
        let Some(idx) = self.playing_playlist_idx() else {
            return;
        };
        let pl = &self.playlists[idx];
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
                    pl.view.scroll_to(i, None, ListScrollFlags::SELECT, None);
                }
                return;
            }
        }
    }

    fn hot_swap_player(&mut self) {
        let (prev_state, prev_idx, prev_pos) = match &self.player {
            Some(p) => (p.state(), p.current_index(), p.position_frames()),
            None => (PlayerState::Stopped, None, 0),
        };
        let playing_idx = self.playing_playlist_idx();

        // Drop the old engine first so ALSA/Pulse releases the device cleanly.
        self.player = None;
        if let Ok(mut slot) = self.player_ref.lock() {
            *slot = std::sync::Weak::new();
        }

        let new_player = make_player(&self.config);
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
                    self.playing_track = None;
                    self.mpris_index = None;
                    self.last_index = None;
                } else if cur_idx == Some(full) {
                    player.stop();
                    let next_idx = full.min(items.len() - 1);
                    self.playing_track = self.playlists[idx]
                        .sort_model
                        .item(next_idx as u32)
                        .and_downcast::<TrackObject>();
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

fn export_playlist_dialog(rc: Rc<RefCell<App>>) {
    let window = rc.borrow().window.clone();
    let dialog = FileDialog::new();
    dialog.set_title("Export Playlist (m3u8)");
    dialog.set_initial_name(Some("playlist.m3u8"));
    dialog.save(Some(&window), gtk4::gio::Cancellable::NONE, move |result| {
        if let Ok(file) = result {
            if let Some(path) = file.path() {
                let app = rc.borrow();
                let idx = app.active_idx();
                let model = &app.playlists[idx].sort_model;
                let mut entries = Vec::new();
                for i in 0..model.n_items() {
                    if let Some(o) = model.item(i).and_downcast::<TrackObject>() {
                        entries.push((PathBuf::from(o.path()), o.artist(), o.title()));
                    }
                }
                let text = muktosur_audio::library::write_m3u8(&entries);
                if let Err(e) = std::fs::write(&path, text) {
                    eprintln!("muktosur: export m3u8: {e}");
                }
            }
        }
    });
}

fn open_files_dialog(rc: Rc<RefCell<App>>) {
    let window = rc.borrow().window.clone();
    let dialog = FileDialog::new();
    dialog.set_title("Open Audio Files");
    let filter = FileFilter::new();
    filter.set_name(Some("Audio"));
    filter.add_mime_type("audio/*");
    for pat in [
        "*.flac", "*.mp3", "*.ogg", "*.opus", "*.wav", "*.m4a", "*.m4b", "*.aac", "*.aif",
        "*.aiff", "*.wv", "*.cue", "*.m3u", "*.m3u8",
    ] {
        filter.add_pattern(pat);
    }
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

fn open_folder_dialog(rc: Rc<RefCell<App>>) {
    let window = rc.borrow().window.clone();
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

#[derive(Clone)]
struct EqEditor {
    rows_box: glib::WeakRef<GtkBox>,
    bands: Rc<RefCell<Vec<EqBand>>>,
    preset_dropdown: DropDown,
    status_label: Label,
    updating: Rc<Cell<bool>>,
    col_kind: SizeGroup,
    col_freq: SizeGroup,
    col_q: SizeGroup,
    col_gain: SizeGroup,
    col_remove: SizeGroup,
}

impl EqEditor {
    fn sync_preset_dropdown(&self) {
        let idx = eq_preset_index(&self.bands.borrow());
        self.updating.set(true);
        self.preset_dropdown.set_selected(idx);
        self.updating.set(false);
    }

    fn update_count_status(&self) {
        let count = self.bands.borrow().len();
        let text = match count {
            0 => "Flat (0 bands)".to_string(),
            1 => "1 band".to_string(),
            n => format!("{n} bands"),
        };
        self.status_label.set_text(&text);
    }

    fn rebuild(&self) {
        let Some(rows_box) = self.rows_box.upgrade() else {
            return;
        };
        while let Some(child) = rows_box.first_child() {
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
            let gain_adj = Adjustment::new(band.gain_db.clamp(-24.0, 24.0), -24.0, 24.0, 0.5, 2.0, 0.0);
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
                    ed.sync_preset_dropdown();
                });
            }
            {
                let ed = self.clone();
                freq_spin.connect_value_changed(move |sb| {
                    if let Some(b) = ed.bands.borrow_mut().get_mut(idx) {
                        b.freq_hz = sb.value();
                    }
                    ed.sync_preset_dropdown();
                });
            }
            {
                let ed = self.clone();
                q_spin.connect_value_changed(move |sb| {
                    if let Some(b) = ed.bands.borrow_mut().get_mut(idx) {
                        b.q = sb.value();
                    }
                    ed.sync_preset_dropdown();
                });
            }
            {
                let ed = self.clone();
                gain_adj.connect_value_changed(move |adj| {
                    if let Some(b) = ed.bands.borrow_mut().get_mut(idx) {
                        b.gain_db = adj.value();
                    }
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

    let eq_bands_current = Rc::new(RefCell::new(cfg.eq_bands.clone()));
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
        rows_box: eq_rows_box.downgrade(),
        bands: eq_bands_current.clone(),
        preset_dropdown: eq_dropdown.clone(),
        status_label: eq_status.clone(),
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
                ed.rebuild();
            }
        });
    }
    let import_btn = Button::with_label("Import AutoEq…");
    {
        let ed = eq_editor.clone();
        let win = window.clone();
        import_btn.connect_clicked(move |_| {
            let dialog = FileDialog::new();
            dialog.set_title("Import AutoEq Profile");
            let filter = FileFilter::new();
            filter.set_name(Some("Text profiles"));
            filter.add_pattern("*.txt");
            dialog.set_default_filter(Some(&filter));
            let ed2 = ed.clone();
            dialog.open(Some(&win), gtk4::gio::Cancellable::NONE, move |result| {
                if let Ok(file) = result {
                    if let Some(path) = file.path() {
                        match std::fs::read_to_string(&path) {
                            Ok(text) => match muktosur_core::dsp::parse_autoeq(&text) {
                                Ok(bands) => {
                                    *ed2.bands.borrow_mut() = bands;
                                    ed2.sync_preset_dropdown();
                                    ed2.rebuild();
                                }
                                Err(e) => {
                                    eprintln!("muktosur: AutoEq import: {e}");
                                    ed2.status_label.set_text(&format!("Import error: {e}"));
                                }
                            },
                            Err(e) => {
                                eprintln!("muktosur: AutoEq read error: {e}");
                                ed2.status_label.set_text(&format!("Read error: {e}"));
                            }
                        }
                    }
                }
            });
        });
    }
    let add_band_btn = Button::with_label("+ Add band");
    {
        let ed = eq_editor.clone();
        add_band_btn.connect_clicked(move |_| {
            ed.bands
                .borrow_mut()
                .push(EqBand::peaking(1000.0, 1.0, 0.0));
            ed.sync_preset_dropdown();
            ed.rebuild();
        });
    }
    let clear_eq_btn = Button::with_label("Reset (Flat)");
    {
        let ed = eq_editor.clone();
        clear_eq_btn.connect_clicked(move |_| {
            ed.bands.borrow_mut().clear();
            ed.sync_preset_dropdown();
            ed.rebuild();
        });
    }

    fn row(label: &str, widget: &impl IsA<gtk4::Widget>) -> GtkBox {
        let b = GtkBox::new(Orientation::Horizontal, 12);
        let l = Label::new(Some(label));
        l.set_xalign(0.0);
        b.append(&l);
        b.append(widget);
        b
    }

    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);
    vbox.append(&row("Output device", &dev_entry));
    vbox.append(&exclusive_btn);
    vbox.append(&fades_btn);
    vbox.append(&row("ReplayGain", &rg_dropdown));
    vbox.append(&row("RG preamp (dB)", &preamp_spin));
    vbox.append(&row("Volume (dB)", &vol_spin));
    vbox.append(&row("Crossfeed", &cf_dropdown));
    {
        let eq_row = GtkBox::new(Orientation::Horizontal, 12);
        let l = Label::new(Some("EQ preset"));
        l.set_xalign(0.0);
        eq_row.append(&l);
        eq_row.append(&eq_dropdown);
        eq_row.append(&import_btn);
        vbox.append(&eq_row);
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
        vbox.append(&header);

        let eq_scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::Automatic)
            .min_content_height(140)
            .max_content_height(240)
            .vexpand(true)
            .child(&eq_rows_box)
            .build();
        vbox.append(&eq_scroll);

        let eq_actions = GtkBox::new(Orientation::Horizontal, 8);
        eq_actions.append(&add_band_btn);
        eq_actions.append(&clear_eq_btn);
        eq_actions.append(&eq_status);
        vbox.append(&eq_actions);
    }

    let buttons = GtkBox::new(Orientation::Horizontal, 6);
    buttons.set_halign(gtk4::Align::End);
    let cancel_btn = Button::with_label("Cancel");
    let apply_btn = Button::with_label("Apply");
    buttons.append(&cancel_btn);
    buttons.append(&apply_btn);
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
        let rc2 = rc.clone();
        let window2 = window.clone();
        apply_btn.connect_clicked(move |_| {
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
            app.config.eq_bands = eq_bands_current.borrow().clone();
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
            app.applying_volume = false;
            app.dirty = true;
            app.save_config();
            drop(app);
            window2.close();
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
    provider.load_from_string(CSS);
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

    // Header bar: open/folder left, centered transport, search+settings right.
    let header = gtk4::HeaderBar::new();
    let open_btn = Button::from_icon_name("document-open-symbolic");
    open_btn.set_tooltip_text(Some("Open files… (Ctrl+O)"));
    let folder_btn = Button::from_icon_name("folder-open-symbolic");
    folder_btn.set_tooltip_text(Some("Open folder…"));
    header.pack_start(&open_btn);
    header.pack_start(&folder_btn);

    let transport = GtkBox::new(Orientation::Horizontal, 6);
    let prev_btn = Button::from_icon_name("media-skip-backward-symbolic");
    let play_btn = Button::from_icon_name("media-playback-start-symbolic");
    play_btn.add_css_class("suggested-action");
    let stop_btn = Button::from_icon_name("media-playback-stop-symbolic");
    let next_btn = Button::from_icon_name("media-skip-forward-symbolic");
    prev_btn.set_tooltip_text(Some("Previous track"));
    play_btn.set_tooltip_text(Some("Play / pause (Space)"));
    stop_btn.set_tooltip_text(Some("Stop"));
    next_btn.set_tooltip_text(Some("Next track"));
    transport.append(&prev_btn);
    transport.append(&play_btn);
    transport.append(&stop_btn);
    transport.append(&next_btn);
    header.set_title_widget(Some(&transport));

    let search_entry = SearchEntry::new();
    search_entry.set_placeholder_text(Some("Filter playlist…"));
    search_entry.set_size_request(190, -1);
    let settings_btn = Button::from_icon_name("preferences-system-symbolic");
    settings_btn.set_tooltip_text(Some("Settings"));
    header.pack_end(&settings_btn);
    header.pack_end(&search_entry);
    window.set_titlebar(Some(&header));

    let vbox = GtkBox::new(Orientation::Vertical, 6);
    vbox.set_margin_top(6);
    vbox.set_margin_bottom(6);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);

    // Now-playing strip: cover, title/artist + seek, time, volume, export.
    let strip = GtkBox::new(Orientation::Horizontal, 12);
    strip.add_css_class("nowplaying-strip");
    let cover_pic = gtk4::Picture::new();
    cover_pic.set_size_request(48, 48);
    cover_pic.set_visible(false);
    cover_pic.set_can_shrink(true);
    cover_pic.set_content_fit(gtk4::ContentFit::Contain);
    cover_pic.add_css_class("nowplaying-cover");

    let np_vbox = GtkBox::new(Orientation::Vertical, 2);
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

    let seek_adj = Adjustment::new(0.0, 0.0, 0.0, 1.0, 0.0, 0.0);
    let seek_scale = Scale::new(Orientation::Horizontal, Some(&seek_adj));
    seek_scale.set_hexpand(true);
    seek_scale.set_draw_value(false);

    let strip_mid = GtkBox::new(Orientation::Vertical, 4);
    strip_mid.set_hexpand(true);
    strip_mid.append(&np_vbox);
    strip_mid.append(&seek_scale);

    let time_label = Label::new(Some("0:00 / 0:00"));
    time_label.add_css_class("time-label");
    let vol_icon = gtk4::Image::from_icon_name("audio-volume-high-symbolic");
    vol_icon.set_icon_size(gtk4::IconSize::Normal);
    vol_icon.add_css_class("nowplaying-artist");
    vol_icon.set_tooltip_text(Some("Volume"));
    let volume_adj = Adjustment::new(config.volume_db, -40.0, 12.0, 0.5, 0.0, 0.0);
    let volume_scale = Scale::new(Orientation::Horizontal, Some(&volume_adj));
    volume_scale.set_draw_value(false);
    volume_scale.set_size_request(140, -1);
    let export_btn = Button::from_icon_name("document-save-symbolic");
    export_btn.set_tooltip_text(Some("Export playlist as m3u8…"));

    strip.append(&cover_pic);
    strip.append(&strip_mid);
    strip.append(&time_label);
    strip.append(&vol_icon);
    strip.append(&volume_scale);
    strip.append(&export_btn);
    vbox.append(&strip);

    let notebook = Notebook::new();
    notebook.set_hexpand(true);
    notebook.set_vexpand(true);
    vbox.append(&notebook);

    let status_label = Label::new(Some("Stopped • no track loaded"));
    status_label.set_xalign(0.0);
    status_label.add_css_class("statusbar");
    vbox.append(&status_label);

    window.set_child(Some(&vbox));

    let player = make_player(&config);
    let player_ref =
        std::sync::Arc::new(std::sync::Mutex::new(std::sync::Arc::downgrade(&player)));
    let mpris = MprisHandle::spawn(player_ref.clone());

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
        status_label: status_label.clone(),
        time_label: time_label.clone(),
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
        last_state: PlayerState::Stopped,
        next_playlist_id: 0,
        cover_pic: cover_pic.clone(),
        cover_gen: 0,
        startup_cued: false,
    };
    let rc = Rc::new(RefCell::new(state));

    // Initial playlists from config.
    {
        let mut app = rc.borrow_mut();
        let saved = if config.playlists.is_empty() {
            vec![PlaylistData {
                name: "Playlist 1".to_string(),
                paths: Vec::new(),
            }]
        } else {
            config.playlists.clone()
        };
        for pl in &saved {
            let idx = app.add_playlist(&rc.clone(), pl.name.clone());
            if !pl.paths.is_empty() {
                let paths: Vec<PathBuf> = pl.paths.iter().map(PathBuf::from).collect();
                app.spawn_loader(idx, paths);
            }
        }
        let active = config
            .active_playlist
            .min(app.playlists.len().saturating_sub(1));
        app.notebook.set_current_page(Some(active as u32));
        if let Some(pl) = saved.get(active) {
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
            if let Some(p) = &rc2.borrow().player {
                p.stop();
            }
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
        export_btn.connect_clicked(move |_| export_playlist_dialog(rc2.clone()));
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
            let mut app = rc2.borrow_mut();
            if app.applying_volume {
                return;
            }
            let db = adj.value();
            app.config.volume_db = db;
            if let Some(p) = &app.player {
                p.set_volume_db(db);
            }
            if let Some(m) = &app.mpris {
                m.set_volume(db_to_gain_pub(db));
            }
            app.dirty = true;
        });
    }
    {
        let rc2 = rc.clone();
        search_entry.connect_search_changed(move |entry| {
            let text = entry.text().to_string();
            let idx = {
                let app = rc2.borrow_mut();
                *app.search_query.borrow_mut() = text;
                app.active_idx()
            };
            let app = rc2.borrow();
            if let Some(pl) = app.playlists.get(idx) {
                pl.filter.changed(FilterChange::Different);
            }
        });
    }

    // Keyboard: Space toggle, Delete removes row, Ctrl+O opens.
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
