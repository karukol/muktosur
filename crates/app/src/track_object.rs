//! Playlist row model: a GObject carrying one track's display data.

use std::cell::{Cell, RefCell};

use gtk4::glib;
use gtk4::glib::subclass::prelude::*;

#[derive(Debug, Clone)]
pub struct TrackData {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_frames: u64,
    pub sample_rate: u32,
    /// CUE virtual-track bounds in source-file frames (None = whole file).
    pub cue_start: Option<u64>,
    pub cue_end: Option<u64>,
}

pub fn format_time(frames: u64, sample_rate: u32) -> String {
    if sample_rate == 0 || frames == 0 {
        return "0:00".to_string();
    }
    let secs = frames / sample_rate as u64;
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

mod imp {
    use super::*;
    use gtk4::glib::prelude::*;

    #[derive(glib::Properties, Default)]
    #[properties(wrapper_type = super::TrackObject)]
    pub struct TrackObject {
        #[property(get, set, construct_only)]
        pub path: RefCell<String>,
        #[property(get, set)]
        pub title: RefCell<String>,
        #[property(get, set)]
        pub artist: RefCell<String>,
        #[property(get, set)]
        pub album: RefCell<String>,
        #[property(get, set, construct_only)]
        pub duration_text: RefCell<String>,
        #[property(get, set, construct_only)]
        pub duration_frames: Cell<u64>,
        #[property(get, set, construct_only)]
        pub sample_rate: Cell<u32>,
        /// 0 = whole file (no CUE offset).
        #[property(get, set, construct_only)]
        pub cue_start: Cell<u64>,
        /// 0 = open-ended (no CUE bound).
        #[property(get, set, construct_only)]
        pub cue_end: Cell<u64>,
        #[property(get, set)]
        pub playing: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TrackObject {
        const NAME: &'static str = "MuktosurTrackObject";
        type Type = super::TrackObject;
    }

    #[glib::derived_properties]
    impl ObjectImpl for TrackObject {}
}

glib::wrapper! {
    pub struct TrackObject(ObjectSubclass<imp::TrackObject>);
}

impl TrackObject {
    pub fn new(data: &TrackData) -> Self {
        glib::Object::builder()
            .property("path", data.path.clone())
            .property("title", data.title.clone())
            .property("artist", data.artist.clone())
            .property("album", data.album.clone())
            .property(
                "duration-text",
                format_time(data.duration_frames, data.sample_rate),
            )
            .property("duration-frames", data.duration_frames)
            .property("sample-rate", data.sample_rate)
            .property("cue-start", data.cue_start.unwrap_or(0))
            .property("cue-end", data.cue_end.unwrap_or(0))
            .build()
    }
}
