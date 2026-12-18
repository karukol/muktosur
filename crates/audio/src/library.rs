//! Playlist interchange formats: CUE sheets and M3U8 playlists.

use std::path::{Path, PathBuf};

pub mod cue {
    use std::path::Path;

    #[derive(Debug, Clone, PartialEq)]
    pub struct CueTrack {
        pub number: u32,
        pub title: Option<String>,
        pub artist: Option<String>,
        /// Start position (`INDEX 01`) in CD frames (75 per second).
        pub start_cd_frames: u64,
        /// Optional pregap start (`INDEX 00`) in the same file, in CD frames.
        /// Marks the end of the preceding track in this file when present.
        pub pregap_cd_frames: Option<u64>,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct CueFile {
        pub file: String,
        /// `TITLE` between this `FILE` and its first `TRACK` (file-level
        /// album title for this file's tracks).
        pub title: Option<String>,
        /// `PERFORMER` between this `FILE` and its first `TRACK`.
        pub artist: Option<String>,
        pub tracks: Vec<CueTrack>,
        /// Trailing pregap (`INDEX 00`) belonging to the first track of the
        /// following `FILE` in multi-file EAC CUE sheets.
        pub trailing_pregap_cd_frames: Option<u64>,
    }

    #[derive(Debug, Clone, PartialEq, Default)]
    pub struct CueSheet {
        pub album_title: Option<String>,
        pub album_artist: Option<String>,
        pub files: Vec<CueFile>,
    }

    fn unquote(s: &str) -> String {
        let s = s.trim();
        if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
            s[1..s.len() - 1].to_string()
        } else {
            s.to_string()
        }
    }

    fn parse_time(s: &str) -> Option<u64> {
        let mut parts = s.split(':');
        let mm: u64 = parts.next()?.parse().ok()?;
        let ss: u64 = parts.next()?.parse().ok()?;
        let ff: u64 = parts.next().unwrap_or("0").parse().ok()?;
        // Checked arithmetic: absurd minute counts must not overflow.
        mm.checked_mul(60)?
            .checked_add(ss)?
            .checked_mul(75)?
            .checked_add(ff)
    }

    pub fn parse_cue(text: &str) -> Result<CueSheet, String> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut sheet = CueSheet::default();
        let mut in_track = false;
        let mut last_has_index01 = false;
        let mut carried_track: Option<CueTrack> = None;

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with("REM") {
                continue;
            }
            let cmd_end = line.find(char::is_whitespace).unwrap_or(line.len());
            let cmd = &line[..cmd_end];
            match cmd {
                "FILE" => {
                    // If the previous FILE closed with a TRACK that only had
                    // INDEX 00 (no INDEX 01), its audio up to INDEX 00 closes
                    // the previous file and the track's metadata/INDEX 01 lives
                    // in this next FILE.
                    let should_carry = !last_has_index01
                        && sheet.files.last().is_some_and(|f| {
                            f.tracks
                                .last()
                                .is_some_and(|t| t.pregap_cd_frames.is_some())
                        });
                    if should_carry {
                        if let Some(prev_file) = sheet.files.last_mut() {
                            if let Some(mut pending) = prev_file.tracks.pop() {
                                if let Some(pregap) = pending.pregap_cd_frames.take() {
                                    prev_file.trailing_pregap_cd_frames = Some(pregap);
                                }
                                carried_track = Some(pending);
                            }
                        }
                    } else if sheet.files.last().is_some_and(|f| f.tracks.is_empty()) {
                        // Do not leak a carried track across an intervening empty FILE.
                        carried_track = None;
                    }
                    let rest = line[cmd_end..].trim();
                    let name = if let Some(after) = rest.strip_prefix('"') {
                        match after.find('"') {
                            Some(end) => after[..end].to_string(),
                            None => after.to_string(),
                        }
                    } else {
                        match rest.rsplit_once(char::is_whitespace) {
                            Some((name, _ty)) => name.trim().to_string(),
                            None => rest.to_string(),
                        }
                    };
                    sheet.files.push(CueFile {
                        file: name,
                        title: None,
                        artist: None,
                        tracks: Vec::new(),
                        trailing_pregap_cd_frames: None,
                    });
                    in_track = false;
                    last_has_index01 = false;
                }
                "TITLE" | "PERFORMER" => {
                    let value = unquote(&line[cmd_end..]);
                    let is_title = cmd == "TITLE";
                    if in_track {
                        if let Some(track) =
                            sheet.files.last_mut().and_then(|f| f.tracks.last_mut())
                        {
                            if is_title {
                                track.title = Some(value);
                            } else {
                                track.artist = Some(value);
                            }
                        }
                    } else if let Some(file) = sheet.files.last_mut() {
                        if is_title {
                            file.title = Some(value);
                        } else {
                            file.artist = Some(value);
                        }
                    } else if is_title {
                        sheet.album_title = Some(value);
                    } else {
                        sheet.album_artist = Some(value);
                    }
                }
                "TRACK" => {
                    let number: u32 = line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0);
                    if sheet.files.is_empty() {
                        sheet.files.push(CueFile {
                            file: String::new(),
                            title: None,
                            artist: None,
                            tracks: Vec::new(),
                            trailing_pregap_cd_frames: None,
                        });
                    }
                    // A carried track keeps its metadata across the FILE
                    // boundary even if this sheet renumbers it: position
                    // across files is authoritative, not the number.
                    let mut track = match carried_track.take() {
                        Some(c) => c,
                        _ => CueTrack {
                            number,
                            title: None,
                            artist: None,
                            start_cd_frames: 0,
                            pregap_cd_frames: None,
                        },
                    };
                    track.number = number;
                    sheet.files.last_mut().unwrap().tracks.push(track);
                    in_track = true;
                    last_has_index01 = false;
                }
                "INDEX" => {
                    let mut parts = line.split_whitespace();
                    let _ = parts.next();
                    let idx_num = parts.next();
                    if let Some(frames) = parts.next().and_then(parse_time) {
                        if let Some(cur_file) = sheet.files.last_mut() {
                            if cur_file.tracks.is_empty() {
                                if let Some(c) = carried_track.take() {
                                    cur_file.tracks.push(c);
                                }
                            }
                            if let Some(track) = cur_file.tracks.last_mut() {
                                match idx_num {
                                    Some("00") => {
                                        track.pregap_cd_frames = Some(frames);
                                    }
                                    Some("01") => {
                                        track.start_cd_frames = frames;
                                        last_has_index01 = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Drop any trailing track that only had INDEX 00 (no INDEX 01),
        // converting its pregap to trailing_pregap_cd_frames so it never
        // turns into a bogus track starting at 00:00:00.
        if !last_has_index01 {
            if let Some(last_file) = sheet.files.last_mut() {
                if last_file
                    .tracks
                    .last()
                    .is_some_and(|t| t.pregap_cd_frames.is_some())
                {
                    if let Some(pending) = last_file.tracks.pop() {
                        last_file.trailing_pregap_cd_frames = pending.pregap_cd_frames;
                    }
                }
            }
        }
        // A pregap after the track start is invalid; drop it rather than
        // overlapping the previous track into this one.
        for file in &mut sheet.files {
            for track in &mut file.tracks {
                if matches!(track.pregap_cd_frames, Some(p) if p > track.start_cd_frames) {
                    track.pregap_cd_frames = None;
                }
            }
        }
        if sheet.files.iter().all(|f| f.tracks.is_empty()) {
            return Err("no tracks in CUE sheet".to_string());
        }
        Ok(sheet)
    }

    pub fn load_cue(path: &Path) -> std::io::Result<CueSheet> {
        let text = std::fs::read_to_string(path)?;
        parse_cue(&text).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct M3uEntry {
    pub path: PathBuf,
    pub title: Option<String>,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
            std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        } else {
            None
        };
        if let Some(v) = decoded {
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn entry_path(line: &str, base_dir: &Path) -> Option<PathBuf> {
    if let Some(rest) = line.strip_prefix("file://") {
        let no_host = if rest.starts_with('/') {
            rest
        } else {
            let idx = rest.find('/')?;
            let host = &rest[..idx];
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            &rest[idx..]
        };
        Some(PathBuf::from(percent_decode(no_host)))
    } else {
        let p = Path::new(line);
        if p.is_absolute() {
            Some(p.to_path_buf())
        } else {
            Some(base_dir.join(p))
        }
    }
}

pub fn parse_m3u8(text: &str, base_dir: &Path) -> Vec<M3uEntry> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = Vec::new();
    let mut pending_title: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(line) = line.strip_prefix('#') {
            if let Some(rest) = line.strip_prefix("EXTINF:") {
                if let Some((_, title)) = rest.split_once(',') {
                    pending_title = Some(title.trim().to_string());
                }
            }
            continue;
        }
        if let Some(path) = entry_path(line, base_dir) {
            out.push(M3uEntry {
                path,
                title: pending_title.take(),
            });
        } else {
            pending_title = None;
        }
    }
    out
}

/// Serialize entries as `#EXTM3U` with `#EXTINF:-1,<artist> - <title>`
/// (or just the title when no artist) followed by the path per entry.
pub fn write_m3u8(entries: &[(PathBuf, String, String)]) -> String {
    let clean = |s: &str| s.replace(['\r', '\n'], " ");
    let mut out = String::from("#EXTM3U\n");
    for (path, artist, title) in entries {
        let artist = clean(artist);
        let title = clean(title);
        let label = if artist.is_empty() {
            title
        } else {
            format!("{artist} - {title}")
        };
        let path_str = clean(&path.display().to_string());
        out.push_str(&format!("#EXTINF:-1,{label}\n{path_str}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cue_sheet() {
        let text = r#"REM GENRE Rock
TITLE "Album Title"
PERFORMER "Album Artist"
FILE "album rip.flac" WAVE
  TRACK 01 AUDIO
    TITLE "First Song"
    PERFORMER "The Artist"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Second Song"
    INDEX 01 03:24:32
"#;
        let sheet = cue::parse_cue(text).unwrap();
        assert_eq!(sheet.album_title.as_deref(), Some("Album Title"));
        assert_eq!(sheet.album_artist.as_deref(), Some("Album Artist"));
        assert_eq!(sheet.files.len(), 1);
        assert_eq!(sheet.files[0].file, "album rip.flac");
        let tracks = &sheet.files[0].tracks;
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].title.as_deref(), Some("First Song"));
        assert_eq!(tracks[0].artist.as_deref(), Some("The Artist"));
        assert_eq!(tracks[0].start_cd_frames, 0);
        assert_eq!(tracks[1].title.as_deref(), Some("Second Song"));
        // 3*60*75 + 24*75 + 32
        assert_eq!(tracks[1].start_cd_frames, 15_332);
    }

    #[test]
    fn parses_single_file_and_multifile_cue_index00_pregaps() {
        let text = r#"TITLE "Mixed Album"
PERFORMER "Various"
FILE "01 - Opening.flac" WAVE
  TRACK 01 AUDIO
    TITLE "Track One"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Track Two"
    INDEX 00 04:00:00
FILE "02 - Track Two.flac" WAVE
  TRACK 02 AUDIO
    INDEX 01 00:00:00
  TRACK 03 AUDIO
    TITLE "Track Three"
    INDEX 00 03:00:00
    INDEX 01 03:02:00
"#;
        let sheet = cue::parse_cue(text).unwrap();
        assert_eq!(sheet.files.len(), 2);
        // File 1 has only Track 01, with trailing pregap at 04:00:00 (18_000 CD frames).
        assert_eq!(sheet.files[0].tracks.len(), 1);
        assert_eq!(sheet.files[0].tracks[0].title.as_deref(), Some("Track One"));
        assert_eq!(sheet.files[0].trailing_pregap_cd_frames, Some(18_000));
        // File 2 inherits Track 02's title from File 1's pregap block and parses Track 03's INDEX 00.
        assert_eq!(sheet.files[1].tracks.len(), 2);
        assert_eq!(sheet.files[1].tracks[0].number, 2);
        assert_eq!(sheet.files[1].tracks[0].title.as_deref(), Some("Track Two"));
        assert_eq!(sheet.files[1].tracks[0].start_cd_frames, 0);
        assert_eq!(sheet.files[1].tracks[0].pregap_cd_frames, None);
        assert_eq!(sheet.files[1].tracks[1].number, 3);
        assert_eq!(sheet.files[1].tracks[1].pregap_cd_frames, Some(13_500));
        assert_eq!(sheet.files[1].tracks[1].start_cd_frames, 13_650);
    }

    #[test]
    fn parses_m3u8_relative_file_urls_and_extinf() {
        let text = "#EXTM3U\n#EXTINF:-1,Artist - Song One\nrelative/track.flac\n\
                    #EXTINF:-1,Second\nfile:///music/my%20song.mp3\n/abs/path.ogg\n";
        let dir = Path::new("/music/pl");
        let entries = parse_m3u8(text, dir);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0].path,
            PathBuf::from("/music/pl/relative/track.flac")
        );
        assert_eq!(entries[0].title.as_deref(), Some("Artist - Song One"));
        assert_eq!(entries[1].path, PathBuf::from("/music/my song.mp3"));
        assert_eq!(entries[1].title.as_deref(), Some("Second"));
        assert_eq!(entries[2].path, PathBuf::from("/abs/path.ogg"));
        assert_eq!(entries[2].title, None);
    }

    #[test]
    fn m3u8_roundtrip_paths() {
        let entries = vec![
            (
                PathBuf::from("/music/a.flac"),
                "Artist".to_string(),
                "Title A".to_string(),
            ),
            (
                PathBuf::from("/music/b.mp3"),
                String::new(),
                "Title B".to_string(),
            ),
        ];
        let text = write_m3u8(&entries);
        assert!(text.starts_with("#EXTM3U\n#EXTINF:-1,Artist - Title A\n/music/a.flac\n"));
        let parsed = parse_m3u8(&text, Path::new("/anywhere"));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].path, PathBuf::from("/music/a.flac"));
        assert_eq!(parsed[0].title.as_deref(), Some("Artist - Title A"));
        assert_eq!(parsed[1].path, PathBuf::from("/music/b.mp3"));
        assert_eq!(parsed[1].title.as_deref(), Some("Title B"));
    }

    #[test]
    fn percent_decode_does_not_panic_on_non_ascii_after_percent() {
        let text = "file:///music/%é%20song.mp3\n/music/100%€_track.flac\n";
        let entries = parse_m3u8(text, Path::new("/music"));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, PathBuf::from("/music/%é song.mp3"));
        assert_eq!(entries[1].path, PathBuf::from("/music/100%€_track.flac"));
    }

    #[test]
    fn m3u8_handles_bom_localhost_and_newlines() {
        let bom_m3u = "\u{feff}#EXTM3U\nfile://localhost/music/a.flac\nfile://server/share/b.mp3\n";
        let entries = parse_m3u8(bom_m3u, Path::new("/fallback"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, PathBuf::from("/music/a.flac"));

        let out = write_m3u8(&[(
            PathBuf::from("/music/track.flac"),
            "Art\nist".to_string(),
            "Ti\rtle".to_string(),
        )]);
        assert_eq!(out.lines().count(), 3);
    }

    #[test]
    fn cue_handles_bom_and_trailing_index00_only() {
        let cue = "\u{feff}FILE \"disc.flac\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 00 01:00:00\n";
        let sheet = cue::parse_cue(cue).unwrap();
        assert_eq!(sheet.files.len(), 1);
        assert_eq!(sheet.files[0].tracks.len(), 1);
        assert_eq!(sheet.files[0].trailing_pregap_cd_frames, Some(60 * 75));
    }
}
