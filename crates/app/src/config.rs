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
    /// Exclusive mode (bit-perfect playback via ReserveDevice1 handover).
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
            Some(path) => match Self::load_from(&path) {
                Ok(cfg) => cfg,
                Err(e) => {
                    if path.exists() {
                        let backup = path.with_extension("toml.bak");
                        eprintln!(
                            "muktosur: failed to load {}: {e}; backing up to {}",
                            path.display(),
                            backup.display()
                        );
                        let _ = std::fs::rename(&path, &backup);
                    }
                    Self::default()
                }
            },
            None => Self::default(),
        }
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let mut cfg: Self = toml::from_str(&text)?;
        cfg.sanitize();
        Ok(cfg)
    }

    /// Clamp and normalize untrusted TOML values so corrupt or hand-edited
    /// configs can never poison the engine with NaN/Inf or out-of-range gains.
    pub fn sanitize(&mut self) {
        self.volume_db = if self.volume_db.is_finite() {
            self.volume_db.clamp(-40.0, 12.0)
        } else {
            0.0
        };
        self.rg_preamp_db = if self.rg_preamp_db.is_finite() {
            self.rg_preamp_db.clamp(-24.0, 24.0)
        } else {
            0.0
        };
        self.rg_mode = match self.rg_mode.trim().to_ascii_lowercase().as_str() {
            "track" => "track".to_string(),
            "album" => "album".to_string(),
            _ => "off".to_string(),
        };
        let dev = self.output_device.trim();
        self.output_device = if dev.is_empty() {
            "default".to_string()
        } else {
            dev.to_string()
        };
        self.eq_bands.truncate(64);
        for b in &mut self.eq_bands {
            b.freq_hz = if b.freq_hz.is_finite() {
                b.freq_hz.clamp(10.0, 24_000.0)
            } else {
                1000.0
            };
            b.q = if b.q.is_finite() {
                b.q.clamp(0.1, 20.0)
            } else {
                1.0
            };
            b.gain_db = if b.gain_db.is_finite() {
                b.gain_db.clamp(-24.0, 24.0)
            } else {
                0.0
            };
        }
        if let Some(cf) = self.crossfeed.as_mut() {
            cf.feed_db = if cf.feed_db.is_finite() {
                cf.feed_db.clamp(-60.0, 0.0)
            } else {
                -6.0
            };
            cf.cutoff_hz = if cf.cutoff_hz.is_finite() {
                cf.cutoff_hz.clamp(100.0, 20_000.0)
            } else {
                700.0
            };
        }
        let mut seen = std::collections::HashSet::new();
        self.library_roots = self
            .library_roots
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && seen.insert(s.clone()))
            .collect();
        self.window_width = self.window_width.clamp(400, 16_384);
        self.window_height = self.window_height.clamp(300, 16_384);
    }

    pub fn save(&self) -> Result<()> {
        match Self::config_path() {
            Some(path) => self.save_to(&path),
            None => Err("no config directory known".into()),
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => {
                std::fs::create_dir_all(p)?;
                p
            }
            _ => Path::new("."),
        };
        let text = toml::to_string(self)?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
        let write_res = (|| -> std::io::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp_path)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp_path, path)?;
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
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
            eq_bands: vec![muktosur_core::dsp::EqBand::peaking(1000.0, 1.4, -3.0)],
            crossfeed: Some(muktosur_core::dsp::CrossfeedConfig::medium()),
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
    fn sanitize_clamps_invalid_and_non_finite_values() {
        let path = std::env::temp_dir().join(format!(
            "muktosur-config-bad-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "volume_db = 999.0\n\
             rg_preamp_db = nan\n\
             rg_mode = \"LOUD\"\n\
             output_device = \"   \"\n\
             window_width = -50\n\
             window_height = 999999\n\
             library_roots = [\" /music \", \"/music\", \"\"]\n\
             [[eq_bands]]\n\
             freq_hz = nan\n\
             q = 999.0\n\
             gain_db = -99.0\n\
             [crossfeed]\n\
             feed_db = 50.0\n\
             cutoff_hz = -10.0\n",
        )
        .unwrap();
        let cfg = Config::load_from(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(cfg.volume_db, 12.0);
        assert_eq!(cfg.rg_preamp_db, 0.0);
        assert_eq!(cfg.rg_mode, "off");
        assert_eq!(cfg.output_device, "default");
        assert_eq!(cfg.window_width, 400);
        assert_eq!(cfg.window_height, 16_384);
        assert_eq!(cfg.library_roots, vec!["/music".to_string()]);
        assert_eq!(cfg.eq_bands[0].freq_hz, 1000.0);
        assert_eq!(cfg.eq_bands[0].q, 20.0);
        assert_eq!(cfg.eq_bands[0].gain_db, -24.0);
        let cf = cfg.crossfeed.unwrap();
        assert_eq!(cf.feed_db, 0.0);
        assert_eq!(cf.cutoff_hz, 100.0);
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
