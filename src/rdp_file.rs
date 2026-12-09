use std::fs;
use std::path::Path;

use crate::config::{parse_host_and_port, AudioMode, BandwidthPreset, ColorDepth, KeyboardHookMode};
use crate::error::{RdpClientError, Result};
use crate::monitors::MonitorMode;
use crate::storage::PcProfile;

/// Decodes raw `.rdp` file bytes supporting UTF-8 (with or without BOM),
/// UTF-16LE (standard Windows `mstsc.exe` export format), and UTF-16BE.
pub fn decode_rdp_bytes(bytes: &[u8]) -> Result<String> {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&u16s)
            .map_err(|e| RdpClientError::Config(format!("invalid UTF-16LE .rdp file: {e}")))
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&u16s)
            .map_err(|e| RdpClientError::Config(format!("invalid UTF-16BE .rdp file: {e}")))
    } else if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        std::str::from_utf8(&bytes[3..])
            .map(str::to_owned)
            .map_err(|e| RdpClientError::Config(format!("invalid UTF-8 .rdp file: {e}")))
    } else {
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|e| RdpClientError::Config(format!("invalid .rdp text encoding: {e}")))
    }
}

/// Parses a standard Windows `.rdp` configuration text into a `PcProfile`.
/// Passwords (`password 51:b:...`) are intentionally ignored.
pub fn parse_rdp_text(content: &str, fallback_name: Option<&str>) -> Result<PcProfile> {
    let mut profile = PcProfile::new_default();
    if let Some(name) = fallback_name {
        profile.name = name.trim().to_owned();
    }

    let mut found_address = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let mut parts = line.splitn(3, ':');
        let Some(key_raw) = parts.next() else {
            continue;
        };
        let Some(kind) = parts.next() else {
            continue;
        };
        let Some(val) = parts.next() else {
            continue;
        };

        let key = key_raw.trim().to_ascii_lowercase();
        let val = val.trim();

        match (key.as_str(), kind.trim()) {
            ("full address" | "alternate full address", "s") if !val.is_empty() => {
                if !found_address || key == "full address" {
                    let (host, port) = parse_host_and_port(val, 3389)?;
                    profile.host = host;
                    profile.port = port;
                    found_address = true;
                }
            }
            ("server port", "i") => {
                if let Ok(p) = val.parse::<u16>() {
                    if p > 0 {
                        profile.port = p;
                    }
                }
            }
            ("username", "s") => {
                if let Some((dom, user)) = val.split_once('\\') {
                    if profile.domain.is_empty() {
                        profile.domain = dom.to_owned();
                    }
                    profile.username = user.to_owned();
                } else {
                    profile.username = val.to_owned();
                }
            }
            ("domain", "s") => {
                profile.domain = val.to_owned();
            }
            ("desktopwidth", "i") => {
                if let Ok(w) = val.parse::<u16>() {
                    if w >= 200 {
                        profile.width = w;
                    }
                }
            }
            ("desktopheight", "i") => {
                if let Ok(h) = val.parse::<u16>() {
                    if h >= 200 {
                        profile.height = h;
                    }
                }
            }
            ("screen mode id", "i") => {
                profile.start_fullscreen = val == "2";
            }
            ("use multimon", "i") => {
                if val == "1" {
                    profile.monitor_mode = MonitorMode::AllMonitors;
                }
            }
            ("session bpp", "i") => {
                profile.color_depth = match val {
                    "16" | "15" => ColorDepth::HighColor16,
                    "24" => ColorDepth::TrueColor24,
                    _ => ColorDepth::TrueColor32,
                };
            }
            ("redirectclipboard", "i") => {
                profile.resources.clipboard = val != "0";
            }
            ("audiomode", "i") => {
                profile.resources.audio_mode = match val {
                    "1" => AudioMode::PlayRemote,
                    "2" => AudioMode::DoNotPlay,
                    _ => AudioMode::PlayLocal,
                };
            }
            ("keyboardhook", "i") => {
                profile.resources.keyboard_mode = match val {
                    "0" => KeyboardHookMode::OnLocal,
                    "2" => KeyboardHookMode::OnlyFullScreen,
                    _ => KeyboardHookMode::OnRemote,
                };
            }
            ("connection type", "i") => {
                let preset = match val {
                    "1" => BandwidthPreset::Modem,
                    "2" | "3" => BandwidthPreset::BroadbandLow,
                    "4" | "5" => BandwidthPreset::BroadbandHigh,
                    "6" => BandwidthPreset::Lan,
                    _ => BandwidthPreset::Auto,
                };
                profile.bandwidth = preset;
                profile.experience = preset.experience_defaults();
            }
            _ => {}
        }
    }

    if !found_address || profile.host.trim().is_empty() {
        return Err(RdpClientError::Config(
            "selected .rdp file does not contain a `full address:s:...` entry".to_owned(),
        ));
    }

    Ok(profile)
}

/// Imports a Windows `.rdp` file from disk into a `PcProfile`.
pub fn import_rdp_file(path: &Path) -> Result<PcProfile> {
    let bytes = fs::read(path)?;
    let text = decode_rdp_bytes(&bytes)?;
    let stem = path.file_stem().and_then(|s| s.to_str());
    parse_rdp_text(&text, stem)
}

/// Serializes a `PcProfile` into a standard Windows `.rdp` file (excluding passwords).
pub fn export_rdp_text(profile: &PcProfile) -> String {
    let full_addr = if profile.port == 3389 {
        profile.host.clone()
    } else {
        format!("{}:{}", profile.host, profile.port)
    };
    let screen_mode = if profile.start_fullscreen { 2 } else { 1 };
    let multimon = if matches!(profile.monitor_mode, MonitorMode::Single) {
        0
    } else {
        1
    };
    let audio_mode = match profile.resources.audio_mode {
        AudioMode::PlayLocal => 0,
        AudioMode::PlayRemote => 1,
        AudioMode::DoNotPlay => 2,
    };
    let keyboard_hook = match profile.resources.keyboard_mode {
        KeyboardHookMode::OnLocal => 0,
        KeyboardHookMode::OnRemote => 1,
        KeyboardHookMode::OnlyFullScreen => 2,
    };
    let conn_type = match profile.bandwidth {
        BandwidthPreset::Modem => 1,
        BandwidthPreset::BroadbandLow => 2,
        BandwidthPreset::BroadbandHigh => 4,
        BandwidthPreset::Lan => 6,
        BandwidthPreset::Auto | BandwidthPreset::Custom => 7,
    };

    let mut lines = vec![
        format!("full address:s:{full_addr}"),
        format!("screen mode id:i:{screen_mode}"),
        format!("use multimon:i:{multimon}"),
        format!("desktopwidth:i:{}", profile.width),
        format!("desktopheight:i:{}", profile.height),
        format!("session bpp:i:{}", profile.color_depth.bits()),
        format!(
            "redirectclipboard:i:{}",
            if profile.resources.clipboard { 1 } else { 0 }
        ),
        format!("audiomode:i:{audio_mode}"),
        format!("keyboardhook:i:{keyboard_hook}"),
        format!("connection type:i:{conn_type}"),
        "authentication level:i:2".to_owned(),
        "prompt for credentials:i:1".to_owned(),
    ];
    if !profile.username.trim().is_empty() {
        lines.push(format!("username:s:{}", profile.username.trim()));
    }
    if !profile.domain.trim().is_empty() {
        lines.push(format!("domain:s:{}", profile.domain.trim()));
    }
    lines.join("\r\n") + "\r\n"
}

/// Writes a `PcProfile` to disk as a `.rdp` file.
pub fn export_rdp_file(profile: &PcProfile, path: &Path) -> Result<()> {
    let content = export_rdp_text(profile);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_rdp_file_and_handles_utf16le() {
        let mut pc = PcProfile::new_default();
        pc.name = "Workstation".to_owned();
        pc.host = "192.0.2.55".to_owned();
        pc.port = 3390;
        pc.username = "alice".to_owned();
        pc.domain = "CORP".to_owned();
        pc.width = 2560;
        pc.height = 1440;
        pc.start_fullscreen = true;
        pc.monitor_mode = MonitorMode::AllMonitors;
        pc.color_depth = ColorDepth::TrueColor24;
        pc.bandwidth = BandwidthPreset::Lan;
        pc.resources.keyboard_mode = KeyboardHookMode::OnlyFullScreen;

        let exported = export_rdp_text(&pc);

        // Encode as UTF-16LE with BOM (Windows mstsc.exe format)
        let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
        for unit in exported.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }

        let decoded = decode_rdp_bytes(&utf16_bytes).expect("utf16le decode");
        let parsed = parse_rdp_text(&decoded, Some("Workstation")).expect("parse rdp");

        assert_eq!(parsed.host, "192.0.2.55");
        assert_eq!(parsed.port, 3390);
        assert_eq!(parsed.username, "alice");
        assert_eq!(parsed.domain, "CORP");
        assert_eq!(parsed.width, 2560);
        assert_eq!(parsed.height, 1440);
        assert!(parsed.start_fullscreen);
        assert_eq!(parsed.monitor_mode, MonitorMode::AllMonitors);
        assert_eq!(parsed.color_depth, ColorDepth::TrueColor24);
        assert_eq!(parsed.bandwidth, BandwidthPreset::Lan);
        assert_eq!(
            parsed.resources.keyboard_mode,
            KeyboardHookMode::OnlyFullScreen
        );
    }
}
