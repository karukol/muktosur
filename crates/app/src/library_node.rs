//! Tree nodes for the Library tab: Artist -> Album -> Track.
//!
//! The hierarchy is fed to `GtkTreeListModel` via a create-children
//! closure; leaf track nodes wrap the same `TrackObject` instances held
//! in `App::lib_tracks`, so identity-based playing tracking keeps working.

use std::cell::RefCell;

use gtk4::glib;
use gtk4::glib::prelude::*;
use gtk4::glib::subclass::prelude::*;

use crate::track_object::TrackObject;

pub const KIND_ARTIST: u8 = 0;
pub const KIND_ALBUM: u8 = 1;
pub const KIND_TRACK: u8 = 2;

mod imp {
    use super::*;

    #[derive(glib::Properties, Default)]
    #[properties(wrapper_type = super::LibraryNode)]
    pub struct LibraryNode {
        #[property(get, set, construct_only)]
        pub label: RefCell<String>,
        #[property(get, set, construct_only)]
        pub kind: std::cell::Cell<u8>,
        #[property(get, set, construct_only)]
        pub track: RefCell<Option<TrackObject>>,
        /// Child nodes (albums for artists, tracks for albums, empty for tracks).
        pub children: RefCell<Vec<super::LibraryNode>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LibraryNode {
        const NAME: &'static str = "MuktosurLibraryNode";
        type Type = super::LibraryNode;
    }

    #[glib::derived_properties]
    impl ObjectImpl for LibraryNode {}
}

glib::wrapper! {
    pub struct LibraryNode(ObjectSubclass<imp::LibraryNode>);
}

impl LibraryNode {
    pub fn new_artist(label: String, children: Vec<LibraryNode>) -> Self {
        let node: Self = glib::Object::builder()
            .property("label", label)
            .property("kind", KIND_ARTIST)
            .build();
        *node.imp().children.borrow_mut() = children;
        node
    }

    pub fn new_album(label: String, children: Vec<LibraryNode>) -> Self {
        let node: Self = glib::Object::builder()
            .property("label", label)
            .property("kind", KIND_ALBUM)
            .build();
        *node.imp().children.borrow_mut() = children;
        node
    }

    pub fn new_track(track: TrackObject) -> Self {
        glib::Object::builder()
            .property("label", track.title())
            .property("kind", KIND_TRACK)
            .property("track", track)
            .build()
    }

    pub fn children(&self) -> Vec<LibraryNode> {
        self.imp().children.borrow().clone()
    }

    /// True if this subtree contains a track matching `pred`
    /// (used by the library search filter for header rows).
    pub fn any_track_matches(&self, pred: &dyn Fn(&TrackObject) -> bool) -> bool {
        let mut stack = vec![self.clone()];
        while let Some(node) = stack.pop() {
            if let Some(track) = node.track() {
                if pred(&track) {
                    return true;
                }
            }
            stack.extend(node.children());
        }
        false
    }
}

#[cfg(any(feature = "gtk4-modern", test))]
fn artist_label(s: &str) -> String {
    if s.is_empty() {
        "(Unknown Artist)".to_string()
    } else {
        s.to_string()
    }
}

#[cfg(any(feature = "gtk4-modern", test))]
fn album_label(s: &str) -> String {
    if s.is_empty() {
        "(Unknown Album)".to_string()
    } else {
        s.to_string()
    }
}

/// Group tracks (pre-sorted by artist, album, title, path) into
/// artist -> album -> track nodes.
#[cfg(any(feature = "gtk4-modern", test))]
pub fn build_library_roots(tracks: &[TrackObject]) -> Vec<LibraryNode> {
    let mut roots = Vec::new();
    let mut i = 0;
    while i < tracks.len() {
        let artist = tracks[i].artist();
        let mut albums = Vec::new();
        while i < tracks.len() && tracks[i].artist() == artist {
            let album = tracks[i].album();
            let mut children = Vec::new();
            while i < tracks.len() && tracks[i].artist() == artist && tracks[i].album() == album {
                children.push(LibraryNode::new_track(tracks[i].clone()));
                i += 1;
            }
            albums.push(LibraryNode::new_album(album_label(&album), children));
        }
        roots.push(LibraryNode::new_artist(artist_label(&artist), albums));
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track_object::TrackData;

    fn track(title: &str, artist: &str, album: &str) -> TrackObject {
        TrackObject::new(&TrackData {
            path: format!("/music/{title}.flac"),
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            duration_frames: 48_000,
            sample_rate: 48_000,
            cue_start: None,
            cue_end: None,
        })
    }

    #[test]
    fn build_roots_groups_artist_album_track() {
        let tracks = vec![
            track("One", "A Artist", "First"),
            track("Two", "A Artist", "First"),
            track("Three", "A Artist", "Second"),
            track("Four", "B Artist", ""),
        ];
        let roots = build_library_roots(&tracks);
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].label(), "A Artist");
        assert_eq!(roots[0].kind(), KIND_ARTIST);
        let albums = roots[0].children();
        assert_eq!(albums.len(), 2);
        assert_eq!(albums[0].label(), "First");
        assert_eq!(albums[1].label(), "Second");
        assert_eq!(albums[0].children().len(), 2);
        assert_eq!(albums[0].children()[0].kind(), KIND_TRACK);
        assert_eq!(albums[0].children()[0].track().unwrap().title(), "One");
        // Empty album groups under the placeholder label.
        let b_albums = roots[1].children();
        assert_eq!(b_albums.len(), 1);
        assert_eq!(b_albums[0].label(), "(Unknown Album)");
    }

    #[test]
    fn any_track_matches_searches_subtree() {
        let roots = build_library_roots(&[track("Hello", "A", "B")]);
        assert!(roots[0].any_track_matches(&|t| t.title() == "Hello"));
        assert!(!roots[0].any_track_matches(&|t| t.title() == "Nope"));
    }
}
