//! Playlist interchange formats: CUE sheets and M3U8 playlists.

use std::path::{Path, PathBuf};

pub mod cue {
    use std::path::Path;

    #[derive(Debug, Clone, PartialEq)]
    pub struct CueTrack {
        pub number: u32,
        pub title: Option<String>,
        pub artist: Option<String>,
        /// Start position in CD frames (75 per second).
        pub start_cd_frames: u64,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct CueFile {
        pub file: String,
        pub tracks: Vec<CueTrack>,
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
        Some(((mm * 60) + ss) * 75 + ff)
    }

    pub fn parse_cue(text: &str) -> Result<CueSheet, String> {
        let mut sheet = CueSheet::default();
        let mut in_track = false;

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with("REM") {
                continue;
            }
            let cmd_end = line.find(char::is_whitespace).unwrap_or(line.len());
            let cmd = &line[..cmd_end];
            match cmd {
                "FILE" => {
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
                        tracks: Vec::new(),
                    });
                    in_track = false;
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
                            tracks: Vec::new(),
                        });
                    }
                    sheet.files.last_mut().unwrap().tracks.push(CueTrack {
                        number,
                        title: None,
                        artist: None,
                        start_cd_frames: 0,
                    });
                    in_track = true;
                }
                "INDEX" => {
                    let mut parts = line.split_whitespace();
                    let _ = parts.next();
                    let is_main = parts.next() == Some("01");
                    if is_main {
                        if let Some(start) = parts.next().and_then(parse_time) {
                            if let Some(track) =
                                sheet.files.last_mut().and_then(|f| f.tracks.last_mut())
                            {
                                track.start_cd_frames = start;
                            }
                        }
                    }
                }
                _ => {}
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

fn entry_path(line: &str, base_dir: &Path) -> PathBuf {
    if let Some(rest) = line.strip_prefix("file://") {
        let no_host = if rest.starts_with('/') {
            rest
        } else {
            rest.split_once('/').map(|x| x.1).unwrap_or(rest)
        };
        PathBuf::from(percent_decode(no_host))
    } else {
        let p = Path::new(line);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    }
}

pub fn parse_m3u8(text: &str, base_dir: &Path) -> Vec<M3uEntry> {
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
        out.push(M3uEntry {
            path: entry_path(line, base_dir),
            title: pending_title.take(),
        });
    }
    out
}

/// Serialize entries as `#EXTM3U` with `#EXTINF:-1,<artist> - <title>`
/// (or just the title when no artist) followed by the path per entry.
pub fn write_m3u8(entries: &[(PathBuf, String, String)]) -> String {
    let mut out = String::from("#EXTM3U\n");
    for (path, artist, title) in entries {
        let label = if artist.is_empty() {
            title.clone()
        } else {
            format!("{artist} - {title}")
        };
        out.push_str(&format!("#EXTINF:-1,{label}\n{}\n", path.display()));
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
}
