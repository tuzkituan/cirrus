//! Settings in ~/.config/cirrus/config.toml and the folders Cirrus keeps its state in.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The local folder kept in sync with the Drive.
    pub folder: Option<PathBuf>,
    /// The rclone path the folder mirrors: the whole My Drive unless changed by hand (for tests).
    pub remote: String,
    /// Minutes between checks for changes made in the cloud.
    pub interval_min: u32,
    pub paused: bool,
    /// The first full sync (bisync --resync) of `folder` has finished.
    pub initialized: bool,
    /// The user started the first sync of `folder`: an unfinished one resumes on its own.
    pub first_sync_approved: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            folder: None,
            remote: "gdrive:".into(),
            interval_min: 60,
            paused: false,
            initialized: false,
            first_sync_approved: false,
        }
    }
}

impl Config {
    pub fn load() -> Self {
        std::fs::read_to_string(config_dir().join("config.toml"))
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("config.toml"), toml::to_string(self)?)?;
        Ok(())
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("cirrus")
}

/// rclone's own config, separate from any the user keeps in ~/.config/rclone.
pub fn rclone_conf() -> PathBuf {
    config_dir().join("rclone.conf")
}

/// Where bisync keeps its listings between runs.
pub fn bisync_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("cirrus").join("bisync")
}

/// Drive files downloaded to preview them before the first sync.
pub fn preview_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("cirrus").join("preview")
}

pub fn autostart_file() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
        .join("autostart")
        .join("io.github.tuzkituan.cirrus.desktop")
}
