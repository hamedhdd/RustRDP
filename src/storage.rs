use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::config::{
    BandwidthPreset, ColorDepth, ExperienceConfig, LocalResourcesConfig, SecurityMode,
};
use crate::graphics::{PresentModePreference, RendererPreference};
use crate::monitors::MonitorMode;

fn default_color_depth() -> ColorDepth {
    ColorDepth::TrueColor32
}

fn default_bandwidth() -> BandwidthPreset {
    BandwidthPreset::BroadbandHigh
}

fn default_true() -> bool {
    true
}

/// Legacy single-session struct kept for one-time automatic migration into `ProfileStore`.
#[derive(Debug, Clone, Deserialize)]
struct LegacySavedSession {
    host: String,
    port: u16,
    username: String,
    domain: String,
    width: u16,
    height: u16,
    #[serde(default)]
    fit_monitor: bool,
    #[serde(default = "default_color_depth")]
    color_depth: ColorDepth,
    security: SecurityMode,
    #[serde(default)]
    start_fullscreen: bool,
    #[serde(default = "default_bandwidth")]
    bandwidth: BandwidthPreset,
    #[serde(default)]
    experience: ExperienceConfig,
    #[serde(default)]
    resources: LocalResourcesConfig,
}

/// A saved remote PC card in the Devices gallery. Passwords are NEVER persisted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PcProfile {
    pub id: String,
    /// Optional friendly label; falls back to `host` / `host:port` when empty.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub favorite: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(default)]
    pub domain: String,
    pub width: u16,
    pub height: u16,
    #[serde(default = "default_true")]
    pub fit_monitor: bool,
    #[serde(default)]
    pub monitor_mode: MonitorMode,
    #[serde(default)]
    pub selected_monitor_index: usize,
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
    /// Trust-on-first-use (TOFU) SHA-256 fingerprint of the remote server's TLS certificate.
    #[serde(default)]
    pub trusted_cert_fingerprint: Option<String>,
    /// Unix epoch timestamp (seconds) of the last successful connection, for Recent sorting.
    #[serde(default)]
    pub last_connected_at: Option<u64>,
    /// Optional link to a reusable entry in `ProfileStore::credentials` (secret lives in Windows Credential Manager).
    #[serde(default)]
    pub credential_id: Option<String>,
    /// True when a per-PC secret is stored in Windows Credential Manager (`RustRDP/pc/<id>`).
    #[serde(default)]
    pub has_stored_secret: bool,
}

impl PcProfile {
    /// Creates a new default PC profile with a unique timestamp-based ID.
    pub fn new_default() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Self {
            id: format!("pc-{nanos}"),
            name: String::new(),
            favorite: false,
            host: String::new(),
            port: 3389,
            username: String::new(),
            domain: String::new(),
            width: 1920,
            height: 1080,
            fit_monitor: true,
            monitor_mode: MonitorMode::Single,
            selected_monitor_index: 0,
            color_depth: ColorDepth::TrueColor32,
            security: SecurityMode::Auto,
            start_fullscreen: true,
            bandwidth: BandwidthPreset::BroadbandHigh,
            experience: BandwidthPreset::BroadbandHigh.experience_defaults(),
            resources: LocalResourcesConfig::default(),
            trusted_cert_fingerprint: None,
            last_connected_at: None,
            credential_id: None,
            has_stored_secret: false,
        }
    }

    /// Label shown on the PC card footer (matches Windows App style).
    pub fn display_title(&self) -> String {
        let trimmed_name = self.name.trim();
        if !trimmed_name.is_empty() {
            return trimmed_name.to_owned();
        }
        let trimmed_host = self.host.trim();
        if trimmed_host.is_empty() {
            return "Untitled PC".to_owned();
        }
        if trimmed_host.contains(':') || self.port == 3389 {
            trimmed_host.to_owned()
        } else {
            format!("{trimmed_host}:{}", self.port)
        }
    }
}

/// Gallery sort ordering for saved remote PCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortMode {
    #[default]
    NameAsc,
    NameDesc,
    Recent,
}

impl SortMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::NameAsc => "A–Z",
            Self::NameDesc => "Z–A",
            Self::Recent => "Recent",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::NameAsc => Self::NameDesc,
            Self::NameDesc => Self::Recent,
            Self::Recent => Self::NameAsc,
        }
    }
}

/// Non-secret metadata for a reusable Password Store entry.
/// The actual secret is stored encrypted inside Windows Credential Manager (`RustRDP/vault/<id>`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedCredentialMeta {
    pub id: String,
    pub label: String,
    pub username: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub updated_at: u64,
}

impl SavedCredentialMeta {
    pub fn new(label: String, username: String, domain: String) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            id: format!("cred-{}", now.as_nanos()),
            label,
            username,
            domain,
            updated_at: now.as_secs(),
        }
    }

    pub fn touch_updated_at(&mut self) {
        self.updated_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(self.updated_at);
    }

    pub fn display_account(&self) -> String {
        let dom = self.domain.trim();
        if dom.is_empty() {
            self.username.clone()
        } else {
            format!("{dom}\\{}", self.username)
        }
    }
}

/// Persisted gallery of saved remote PCs and UI view preferences.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileStore {
    #[serde(default)]
    pub profiles: Vec<PcProfile>,
    #[serde(default = "default_true")]
    pub sort_asc: bool,
    #[serde(default)]
    pub sort_mode: SortMode,
    #[serde(default = "default_true")]
    pub grid_view: bool,
    #[serde(default)]
    pub renderer_preference: RendererPreference,
    #[serde(default)]
    pub present_mode: PresentModePreference,
    /// Reusable named credential metadata (secrets live strictly in Windows Credential Manager).
    #[serde(default)]
    pub credentials: Vec<SavedCredentialMeta>,
    /// Automatically check GitHub Releases for newer RustRDP versions on launch.
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
}

impl Default for ProfileStore {
    fn default() -> Self {
        Self {
            profiles: Vec::new(),
            sort_asc: true,
            sort_mode: SortMode::NameAsc,
            grid_view: true,
            renderer_preference: RendererPreference::Auto,
            present_mode: PresentModePreference::AutoNoVsync,
            credentials: Vec::new(),
            auto_check_updates: true,
        }
    }
}

fn base_config_root() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);

    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));

    base
}

/// Returns the platform-appropriate config directory for `RustRDP`.
fn config_dir() -> Option<PathBuf> {
    base_config_root().map(|dir| dir.join("RustRDP"))
}

pub fn profiles_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("profiles.json"))
}

/// Loads `ProfileStore`, automatically migrating legacy `rust-rdp-client` profiles or `last_session.json`.
pub fn load_profiles() -> ProfileStore {
    if let Some(path) = profiles_path() {
        if let Some(store) = load_store_from_path(&path) {
            return store;
        }
    }

    // One-time migration from previous `rust-rdp-client` config directory
    if let Some(legacy_dir) = base_config_root().map(|d| d.join("rust-rdp-client")) {
        let old_profiles = legacy_dir.join("profiles.json");
        if let Some(store) = load_store_from_path(&old_profiles) {
            save_profiles(&store);
            return store;
        }

        let legacy_path = legacy_dir.join("last_session.json");
        if let Ok(raw) = fs::read_to_string(&legacy_path) {
            if let Ok(legacy) = serde_json::from_str::<LegacySavedSession>(&raw) {
                if !legacy.host.trim().is_empty() {
                    let mut profile = PcProfile::new_default();
                    profile.host = legacy.host;
                    profile.port = legacy.port;
                    profile.username = legacy.username;
                    profile.domain = legacy.domain;
                    profile.width = legacy.width;
                    profile.height = legacy.height;
                    profile.fit_monitor = legacy.fit_monitor;
                    profile.color_depth = legacy.color_depth;
                    profile.security = legacy.security;
                    profile.start_fullscreen = legacy.start_fullscreen;
                    profile.bandwidth = legacy.bandwidth;
                    profile.experience = legacy.experience;
                    profile.resources = legacy.resources;
                    let store = ProfileStore {
                        profiles: vec![profile],
                        ..Default::default()
                    };
                    save_profiles(&store);
                    return store;
                }
            }
        }
    }

    ProfileStore::default()
}

/// Persists `ProfileStore` (never containing passwords) to disk.
pub fn save_profiles(store: &ProfileStore) {
    let Some(path) = profiles_path() else {
        return;
    };
    if let Err(err) = save_store_to_path(&path, store) {
        warn!(error = %err, path = %path.display(), "failed to persist PC profiles");
    }
}

fn load_store_from_path(path: &Path) -> Option<ProfileStore> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_store_to_path(path: &Path, store: &ProfileStore) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(store)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::write(path, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_profile_store_without_password() {
        let mut path = std::env::temp_dir();
        path.push(format!("rust_rdp_profiles_test_{}.json", std::process::id()));

        let mut cred = SavedCredentialMeta::new(
            "Corp Admin".to_owned(),
            "alice".to_owned(),
            "CORP".to_owned(),
        );
        cred.id = "cred-100".to_owned();
        cred.updated_at = 1797000000;

        let mut pc = PcProfile::new_default();
        pc.name = "Workstation".to_owned();
        pc.host = "rdp.example.com".to_owned();
        pc.port = 20574;
        pc.username = "alice".to_owned();
        pc.favorite = true;
        pc.monitor_mode = MonitorMode::AllMonitors;
        pc.credential_id = Some(cred.id.clone());
        pc.has_stored_secret = false;

        let store = ProfileStore {
            profiles: vec![pc],
            sort_asc: true,
            sort_mode: SortMode::NameAsc,
            grid_view: true,
            renderer_preference: RendererPreference::Vulkan,
            present_mode: PresentModePreference::Mailbox,
            credentials: vec![cred],
            auto_check_updates: true,
        };

        save_store_to_path(&path, &store).expect("save store");
        let raw = fs::read_to_string(&path).expect("read json");
        assert!(!raw.contains("password"));

        let loaded = load_store_from_path(&path).expect("load store");
        assert_eq!(loaded, store);

        let _ = fs::remove_file(&path);
    }
}
