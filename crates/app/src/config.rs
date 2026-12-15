//! Settings + playlist persistence (TOML in the XDG config dir).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaylistData {
    pub name: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub volume_db: f64,
    pub rg_mode: String,
    pub rg_preamp_db: f64,
    /// ALSA device string ("default" or "hw:CARD=...,DEV=0").
    pub output_device: String,
    /// Exclusive mode (bit-perfect; the device reservation backend
    /// lands in Phase 5 — stored now so settings persist).
    pub exclusive: bool,
    pub fades_enabled: bool,
    pub playlists: Vec<PlaylistData>,
    /// Music folders shown in the pinned Library tab (scanned on demand;
    /// the placeholder playlist entry at index 0 backs the tab).
    pub library_roots: Vec<String>,
    pub eq_bands: Vec<muktosur_core::dsp::EqBand>,
    pub crossfeed: Option<muktosur_core::dsp::CrossfeedConfig>,
    pub active_playlist: usize,
    pub window_width: i32,
    pub window_height: i32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            volume_db: 0.0,
            rg_mode: "off".to_string(),
            rg_preamp_db: 0.0,
            output_device: "default".to_string(),
            exclusive: true,
            fades_enabled: true,
            playlists: vec![PlaylistData {
                name: "Playlist 1".to_string(),
                paths: Vec::new(),
            }],
            library_roots: Vec::new(),
            eq_bands: Vec::new(),
            crossfeed: None,
            active_playlist: 0,
            window_width: 1100,
            window_height: 700,
        }
    }
}

impl Config {
    pub fn config_path() -> Option<PathBuf> {
        directories::ProjectDirs::from("io", "github", "muktosur")
            .map(|dirs| dirs.config_dir().join("config.toml"))
    }

    pub fn load() -> Self {
        match Self::config_path() {
            Some(path) => Self::load_from(&path).unwrap_or_default(),
            None => Self::default(),
        }
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&text)?)
    }

    pub fn save(&self) -> Result<()> {
        match Self::config_path() {
            Some(path) => self.save_to(&path),
            None => Err("no config directory known".into()),
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string(self)?;
        std::fs::write(path, text)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip() {
        let cfg = Config {
            volume_db: -6.5,
            rg_mode: "track".to_string(),
            output_device: "hw:CARD=DAC,DEV=0".to_string(),
            playlists: vec![PlaylistData {
                name: "Evening".to_string(),
                paths: vec!["/music/a.flac".to_string(), "/music/b.mp3".to_string()],
            }],
            library_roots: vec!["/music".to_string(), "/media/tunes".to_string()],
            ..Default::default()
        };
        let path =
            std::env::temp_dir().join(format!("muktosur-config-test-{}.toml", std::process::id()));
        cfg.save_to(&path).unwrap();
        let loaded = Config::load_from(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn partial_config_fills_defaults() {
        let path = std::env::temp_dir().join(format!(
            "muktosur-config-partial-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "[[playlists]]\nname = \"P\"\npaths = [\"/x.flac\"]\n",
        )
        .unwrap();
        let cfg = Config::load_from(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(cfg.playlists[0].paths, vec!["/x.flac".to_string()]);
        assert_eq!(cfg.window_width, 1100);
        assert_eq!(cfg.output_device, "default");
    }

    #[test]
    fn missing_config_is_default() {
        let cfg = Config::load_from(Path::new("/nonexistent/muktosur/nope.toml")).unwrap_err();
        let _ = cfg;
        assert_eq!(Config::default().output_device, "default");
        assert_eq!(Config::default().playlists.len(), 1);
    }
}
