use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use ironrdp::pdu::rdp::client_info::PerformanceFlags;
use serde::{Deserialize, Serialize};

use crate::error::{RdpClientError, Result};
use crate::monitors::MonitorInfo;

/// Security protocol preference for the RDP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecurityMode {
    /// Network Level Authentication (CredSSP over TLS).
    Nla,
    /// TLS security without CredSSP.
    Tls,
    /// Negotiate either NLA or TLS automatically.
    Auto,
}

/// Bandwidth / experience presets matching Windows Remote Desktop Connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BandwidthPreset {
    Auto,
    Lan,
    BroadbandHigh,
    BroadbandLow,
    Modem,
    Custom,
}

impl BandwidthPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Detect automatically",
            Self::Lan => "LAN (10 Mbps or higher)",
            Self::BroadbandHigh => "High-speed broadband (2–10 Mbps)",
            Self::BroadbandLow => "Low-speed broadband (256 Kbps–2 Mbps)",
            Self::Modem => "Modem (56 Kbps)",
            Self::Custom => "Custom",
        }
    }

    pub fn experience_defaults(self) -> ExperienceConfig {
        match self {
            Self::Auto | Self::Lan => ExperienceConfig {
                desktop_background: true,
                font_smoothing: true,
                desktop_composition: true,
                full_window_drag: true,
                menu_animations: false,
                visual_styles: true,
                remotefx: true,
                lossy_compression: true,
                adaptive_gfx: true,
            },
            Self::BroadbandHigh => ExperienceConfig {
                desktop_background: false,
                font_smoothing: true,
                desktop_composition: true,
                full_window_drag: false,
                menu_animations: false,
                visual_styles: true,
                remotefx: true,
                lossy_compression: true,
                adaptive_gfx: true,
            },
            Self::BroadbandLow => ExperienceConfig {
                desktop_background: false,
                font_smoothing: true,
                desktop_composition: true,
                full_window_drag: false,
                menu_animations: false,
                visual_styles: false,
                remotefx: true,
                lossy_compression: true,
                adaptive_gfx: true,
            },
            Self::Modem => ExperienceConfig {
                desktop_background: false,
                font_smoothing: false,
                desktop_composition: true,
                full_window_drag: false,
                menu_animations: false,
                visual_styles: false,
                remotefx: true,
                lossy_compression: true,
                adaptive_gfx: true,
            },
            Self::Custom => ExperienceConfig::default(),
        }
    }

    pub fn recommended_color_depth(self) -> ColorDepth {
        ColorDepth::TrueColor32
    }
}

/// Color depth options matching Windows RDP Display settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorDepth {
    HighColor16,
    TrueColor24,
    TrueColor32,
}

impl ColorDepth {
    pub fn bits(self) -> u32 {
        match self {
            Self::HighColor16 => 16,
            Self::TrueColor24 => 24,
            Self::TrueColor32 => 32,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::HighColor16 => "High Color (16 bit)",
            Self::TrueColor24 => "True Color (24 bit)",
            Self::TrueColor32 => "Highest Quality (32 bit)",
        }
    }
}

/// Remote audio playback destination matching Windows RDP Local Resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    PlayLocal,
    PlayRemote,
    DoNotPlay,
}

impl AudioMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::PlayLocal => "Play on this computer",
            Self::PlayRemote => "Play on remote computer",
            Self::DoNotPlay => "Do not play",
        }
    }
}

/// Controls where Windows system key combinations (`Alt+Tab`, `Win`, `Ctrl+Alt+End`) are applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyboardHookMode {
    /// Forward all Windows key combinations to the remote computer whenever the session window is focused.
    OnRemote,
    /// Forward Windows key combinations to the remote computer only in full-screen mode.
    OnlyFullScreen,
    /// Keep Windows key combinations on this computer (still translates `Ctrl+Alt+End` to remote `Ctrl+Alt+Del`).
    OnLocal,
}

impl KeyboardHookMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::OnRemote => "On the remote computer",
            Self::OnlyFullScreen => "Only when using the full screen",
            Self::OnLocal => "On this computer",
        }
    }
}

fn default_keyboard_hook_mode() -> KeyboardHookMode {
    KeyboardHookMode::OnRemote
}

fn default_true() -> bool {
    true
}

/// Individual visual performance toggles (Windows RDP Experience tab).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperienceConfig {
    pub desktop_background: bool,
    pub font_smoothing: bool,
    pub desktop_composition: bool,
    pub full_window_drag: bool,
    pub menu_animations: bool,
    pub visual_styles: bool,
    /// Enable RemoteFX / QOI tile compression codecs for smoother remote streaming.
    #[serde(default = "default_true")]
    pub remotefx: bool,
    /// Allow lossy color subsampling for lower bandwidth and faster updates.
    #[serde(default = "default_true")]
    pub lossy_compression: bool,
    /// Enable [MS-RDPEGFX] Adaptive Graphics Pipeline (H.264 AVC420 / ClearCodec) for high FPS.
    #[serde(default = "default_true")]
    pub adaptive_gfx: bool,
}

impl Default for ExperienceConfig {
    fn default() -> Self {
        BandwidthPreset::BroadbandHigh.experience_defaults()
    }
}

impl ExperienceConfig {
    /// Converts user-facing experience toggles into IronRDP `PerformanceFlags`.
    pub fn to_performance_flags(self) -> PerformanceFlags {
        let mut flags = PerformanceFlags::empty();
        if !self.desktop_background {
            flags |= PerformanceFlags::DISABLE_WALLPAPER;
        }
        if self.font_smoothing {
            flags |= PerformanceFlags::ENABLE_FONT_SMOOTHING;
        }
        if self.desktop_composition {
            flags |= PerformanceFlags::ENABLE_DESKTOP_COMPOSITION;
        }
        if !self.full_window_drag {
            flags |= PerformanceFlags::DISABLE_FULLWINDOWDRAG;
        }
        if !self.menu_animations {
            flags |= PerformanceFlags::DISABLE_MENUANIMATIONS;
        }
        if !self.visual_styles {
            flags |= PerformanceFlags::DISABLE_THEMING;
        }
        flags
    }
}

/// Local devices and virtual channel redirection settings (Windows RDP Local Resources tab).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalResourcesConfig {
    pub clipboard: bool,
    pub redirect_drive: bool,
    pub drive_name: String,
    pub drive_path: String,
    pub audio_mode: AudioMode,
    #[serde(default = "default_keyboard_hook_mode")]
    pub keyboard_mode: KeyboardHookMode,
    pub dynamic_resize: bool,
}

impl Default for LocalResourcesConfig {
    fn default() -> Self {
        Self {
            clipboard: true,
            redirect_drive: false,
            drive_name: "LocalShare".to_owned(),
            drive_path: String::new(),
            audio_mode: AudioMode::PlayLocal,
            keyboard_mode: KeyboardHookMode::OnRemote,
            dynamic_resize: true,
        }
    }
}

/// Command-line arguments for the pure-Rust RDP client.
/// All connection fields are optional when launching the interactive GUI.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "RustRDP",
    version,
    about = "RustRDP — Pure-Rust Remote Desktop Client without Windows mstsc libraries"
)]
pub struct CliArgs {
    /// Target RDP server hostname, IP, or `host:port`.
    #[arg(short = 'H', long, env = "RDP_HOST")]
    pub host: Option<String>,

    /// Target RDP server TCP port (overridden if `--host` includes `:port`).
    #[arg(short = 'P', long, default_value_t = 3389, env = "RDP_PORT")]
    pub port: u16,

    /// Username for authentication.
    #[arg(short = 'u', long, env = "RDP_USERNAME")]
    pub username: Option<String>,

    /// Password for authentication.
    #[arg(short = 'p', long, env = "RDP_PASSWORD")]
    pub password: Option<String>,

    /// Optional Active Directory / Windows domain name.
    #[arg(short = 'd', long, env = "RDP_DOMAIN")]
    pub domain: Option<String>,

    /// Desktop width in pixels.
    #[arg(long, default_value_t = 1280)]
    pub width: u16,

    /// Desktop height in pixels.
    #[arg(long, default_value_t = 720)]
    pub height: u16,

    /// Security negotiation mode.
    #[arg(long, value_enum, default_value_t = SecurityMode::Auto)]
    pub security: SecurityMode,

    /// Bandwidth / experience preset.
    #[arg(long, value_enum, default_value_t = BandwidthPreset::BroadbandHigh)]
    pub bandwidth: BandwidthPreset,

    /// Start the session in full-screen mode.
    #[arg(long, default_value_t = false)]
    pub fullscreen: bool,

    /// Run without opening a GUI window (requires --host, --username, --password).
    #[arg(long, default_value_t = false)]
    pub headless: bool,

    /// Optional path to save a PNG screenshot of the remote desktop once rendered.
    #[arg(long)]
    pub screenshot: Option<PathBuf>,
}

/// Validated runtime configuration for an RDP session.
#[derive(Debug, Clone)]
pub struct RdpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub domain: Option<String>,
    pub width: u16,
    pub height: u16,
    pub color_depth: ColorDepth,
    pub security: SecurityMode,
    pub experience: ExperienceConfig,
    pub resources: LocalResourcesConfig,
    /// Optional multi-monitor layout sent via MS-RDPEDISP upon connection.
    pub monitor_layout: Vec<MonitorInfo>,
    pub screenshot: Option<PathBuf>,
}

impl RdpConfig {
    /// Validates explicit connection parameters (used by both GUI and headless CLI).
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        raw_host: &str,
        default_port: u16,
        username: String,
        password: String,
        domain: Option<String>,
        width: u16,
        height: u16,
        color_depth: ColorDepth,
        security: SecurityMode,
        experience: ExperienceConfig,
        mut resources: LocalResourcesConfig,
        monitor_layout: Vec<MonitorInfo>,
        screenshot: Option<PathBuf>,
    ) -> Result<Self> {
        let (host, port) = parse_host_and_port(raw_host, default_port)?;
        if username.trim().is_empty() {
            return Err(RdpClientError::Config("username must not be empty".into()));
        }
        if width < 200 || height < 200 {
            return Err(RdpClientError::Config(
                "desktop dimensions must be at least 200x200".into(),
            ));
        }

        if resources.redirect_drive {
            let trimmed_path = resources.drive_path.trim().to_owned();
            if trimmed_path.is_empty() {
                return Err(RdpClientError::Config(
                    "local folder path is required when drive redirection is enabled".into(),
                ));
            }
            if !std::path::Path::new(&trimmed_path).is_dir() {
                return Err(RdpClientError::Config(format!(
                    "redirected folder does not exist or is not a directory: '{trimmed_path}'"
                )));
            }
            resources.drive_path = trimmed_path;
            if resources.drive_name.trim().is_empty() {
                resources.drive_name = "LocalShare".to_owned();
            } else {
                resources.drive_name = resources.drive_name.trim().to_owned();
            }
        }

        Ok(Self {
            host,
            port,
            username,
            password,
            domain: domain.filter(|d| !d.trim().is_empty()),
            width,
            height,
            color_depth,
            security,
            experience,
            resources,
            monitor_layout,
            screenshot,
        })
    }

    /// Converts CLI arguments into an `RdpConfig` when all required fields are present.
    pub fn from_cli(args: CliArgs) -> Result<Self> {
        let raw_host = args
            .host
            .ok_or_else(|| RdpClientError::Config("--host is required in headless mode".into()))?;
        let username = args.username.ok_or_else(|| {
            RdpClientError::Config("--username is required in headless mode".into())
        })?;
        let password = args.password.ok_or_else(|| {
            RdpClientError::Config("--password is required in headless mode".into())
        })?;

        Self::build(
            &raw_host,
            args.port,
            username,
            password,
            args.domain,
            args.width,
            args.height,
            args.bandwidth.recommended_color_depth(),
            args.security,
            args.bandwidth.experience_defaults(),
            LocalResourcesConfig::default(),
            Vec::new(),
            args.screenshot,
        )
    }

    /// Returns the `host:port` socket address string (wrapping IPv6 literals in brackets).
    pub fn socket_addr(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Returns `(enable_tls, enable_credssp)` flags for `ironrdp::connector::Config`.
    pub fn security_flags(&self) -> (bool, bool) {
        match self.security {
            SecurityMode::Nla => (true, true),
            SecurityMode::Tls => (true, false),
            SecurityMode::Auto => (true, true),
        }
    }
}

/// Parses `host` or `host:port` (or `[ipv6]:port`) into `(bare_host, port)`.
pub fn parse_host_and_port(raw_host: &str, default_port: u16) -> Result<(String, u16)> {
    let trimmed = raw_host.trim();
    if trimmed.is_empty() {
        return Err(RdpClientError::Config("host must not be empty".into()));
    }

    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((addr, after)) = rest.split_once(']') {
            if addr.is_empty() {
                return Err(RdpClientError::Config("empty IPv6 host".into()));
            }
            if after.is_empty() {
                return Ok((addr.to_owned(), default_port));
            }
            if let Some(port_str) = after.strip_prefix(':') {
                let port = parse_port(port_str)?;
                return Ok((addr.to_owned(), port));
            }
            return Err(RdpClientError::Config(format!(
                "invalid host format: {trimmed}"
            )));
        }
        return Err(RdpClientError::Config(format!(
            "unclosed IPv6 bracket in host: {trimmed}"
        )));
    }

    if trimmed.matches(':').count() > 1 {
        return Ok((trimmed.to_owned(), default_port));
    }

    if let Some((host, port_str)) = trimmed.split_once(':') {
        let host = host.trim();
        if host.is_empty() {
            return Err(RdpClientError::Config("host must not be empty".into()));
        }
        let port = parse_port(port_str)?;
        return Ok((host.to_owned(), port));
    }

    Ok((trimmed.to_owned(), default_port))
}

fn parse_port(port_str: &str) -> Result<u16> {
    let port: u16 = port_str.trim().parse().map_err(|_| {
        RdpClientError::Config(format!("invalid TCP port: '{}'", port_str.trim()))
    })?;
    if port == 0 {
        return Err(RdpClientError::Config("TCP port must be 1..=65535".into()));
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_args() -> CliArgs {
        CliArgs {
            host: Some("192.0.2.10".to_owned()),
            port: 3389,
            username: Some("alice".to_owned()),
            password: Some("secret".to_owned()),
            domain: Some("CORP".to_owned()),
            width: 1280,
            height: 720,
            security: SecurityMode::Nla,
            bandwidth: BandwidthPreset::BroadbandHigh,
            fullscreen: false,
            headless: false,
            screenshot: None,
        }
    }

    #[test]
    fn validates_valid_config() {
        let cfg = RdpConfig::from_cli(sample_args()).expect("valid config");
        assert_eq!(cfg.socket_addr(), "192.0.2.10:3389");
        assert_eq!(cfg.security_flags(), (true, true));
        assert_eq!(cfg.color_depth.bits(), 32);
    }

    #[test]
    fn parses_host_with_custom_port() {
        let mut args = sample_args();
        args.host = Some("rdp.example.com:20574".to_owned());
        let cfg = RdpConfig::from_cli(args).expect("host:port config");
        assert_eq!(cfg.host, "rdp.example.com");
        assert_eq!(cfg.port, 20574);
        assert_eq!(cfg.socket_addr(), "rdp.example.com:20574");
    }

    #[test]
    fn parses_ipv6_with_and_without_port() {
        assert_eq!(
            parse_host_and_port("[::1]:20574", 3389).unwrap(),
            ("::1".to_owned(), 20574)
        );
        assert_eq!(
            parse_host_and_port("::1", 3389).unwrap(),
            ("::1".to_owned(), 3389)
        );
    }

    #[test]
    fn maps_bandwidth_presets_to_performance_flags() {
        let modem_flags = BandwidthPreset::Modem.experience_defaults().to_performance_flags();
        assert!(modem_flags.contains(PerformanceFlags::DISABLE_WALLPAPER));
        assert!(modem_flags.contains(PerformanceFlags::DISABLE_THEMING));
        assert!(!modem_flags.contains(PerformanceFlags::ENABLE_FONT_SMOOTHING));

        let lan_flags = BandwidthPreset::Lan.experience_defaults().to_performance_flags();
        assert!(!lan_flags.contains(PerformanceFlags::DISABLE_WALLPAPER));
        assert!(lan_flags.contains(PerformanceFlags::ENABLE_FONT_SMOOTHING));
        assert!(lan_flags.contains(PerformanceFlags::ENABLE_DESKTOP_COMPOSITION));
    }

    #[test]
    fn rejects_empty_host_and_tiny_dimensions() {
        let mut args = sample_args();
        args.host = Some("   ".to_owned());
        assert!(RdpConfig::from_cli(args).is_err());

        let mut args = sample_args();
        args.width = 100;
        assert!(RdpConfig::from_cli(args).is_err());
    }
}
