use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::config::{
    BandwidthPreset, ColorDepth, ExperienceConfig, LocalResourcesConfig, SecurityMode,
};

fn default_color_depth() -> ColorDepth {
    ColorDepth::TrueColor32
}

fn default_bandwidth() -> BandwidthPreset {
    BandwidthPreset::BroadbandHigh
}

/// Persisted last-session preferences. Passwords are intentionally excluded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedSession {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub domain: String,
    pub width: u16,
    pub height: u16,
    #[serde(default)]
    pub fit_monitor: bool,
    #[serde(default = "default_color_depth")]
    pub color_depth: ColorDepth,
    pub security: SecurityMode,
    #[serde(default)]
    pub start_fullscreen: bool,
    #[serde(default = "default_bandwidth")]
    pub bandwidth: BandwidthPreset,
    #[serde(default)]
    pub experience: ExperienceConfig,
    #[serde(default)]
    pub resources: LocalResourcesConfig,
}

/// Returns the platform-appropriate config file path for saving last login info.
pub fn default_config_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);

    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));

    base.map(|dir| dir.join("rust-rdp-client").join("last_session.json"))
}

/// Loads the previously saved session info, returning `None` if missing or invalid.
pub fn load_last_session() -> Option<SavedSession> {
    let path = default_config_path()?;
    load_from_path(&path)
}

/// Persists non-sensitive session settings (never the password) to disk.
pub fn save_last_session(session: &SavedSession) {
    let Some(path) = default_config_path() else {
        return;
    };
    if let Err(err) = save_to_path(&path, session) {
        warn!(error = %err, path = %path.display(), "failed to persist last session");
    }
}

fn load_from_path(path: &Path) -> Option<SavedSession> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_to_path(path: &Path, session: &SavedSession) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(session)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::write(path, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_saved_session_without_password() {
        let mut path = std::env::temp_dir();
        path.push(format!("rust_rdp_test_{}.json", std::process::id()));

        let session = SavedSession {
            host: "rdp.example.com:20574".to_owned(),
            port: 3389,
            username: "alice".to_owned(),
            domain: "CORP".to_owned(),
            width: 1920,
            height: 1080,
            fit_monitor: true,
            color_depth: ColorDepth::TrueColor32,
            security: SecurityMode::Auto,
            start_fullscreen: true,
            bandwidth: BandwidthPreset::Lan,
            experience: BandwidthPreset::Lan.experience_defaults(),
            resources: LocalResourcesConfig::default(),
        };

        save_to_path(&path, &session).expect("save session");
        let raw = fs::read_to_string(&path).expect("read json");
        assert!(!raw.contains("password"));

        let loaded = load_from_path(&path).expect("load session");
        assert_eq!(loaded, session);

        let _ = fs::remove_file(&path);
    }
}
