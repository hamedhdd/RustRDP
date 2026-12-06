use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::error::{RdpClientError, Result};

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

/// Command-line arguments for the pure-Rust RDP client.
/// All connection fields are optional when launching the interactive GUI.
#[derive(Debug, Parser)]
#[command(
    name = "rust-rdp-client",
    version,
    about = "Pure-Rust RDP client powered by IronRDP (no Windows mstsc libraries)"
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
    pub security: SecurityMode,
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
        security: SecurityMode,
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

        Ok(Self {
            host,
            port,
            username,
            password,
            domain: domain.filter(|d| !d.trim().is_empty()),
            width,
            height,
            security,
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
            args.security,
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

    // Bracketed IPv6: `[::1]:20574` or `[::1]`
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

    // Bare IPv6 without brackets (more than one colon) -> keep as-is with default_port
    if trimmed.matches(':').count() > 1 {
        return Ok((trimmed.to_owned(), default_port));
    }

    // `hostname:port`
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
            host: Some("192.168.1.50".to_owned()),
            port: 3389,
            username: Some("alice".to_owned()),
            password: Some("secret".to_owned()),
            domain: Some("CORP".to_owned()),
            width: 1280,
            height: 720,
            security: SecurityMode::Nla,
            fullscreen: false,
            headless: false,
            screenshot: None,
        }
    }

    #[test]
    fn validates_valid_config() {
        let cfg = RdpConfig::from_cli(sample_args()).expect("valid config");
        assert_eq!(cfg.socket_addr(), "192.168.1.50:3389");
        assert_eq!(cfg.security_flags(), (true, true));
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
    fn rejects_empty_host_and_tiny_dimensions() {
        let mut args = sample_args();
        args.host = Some("   ".to_owned());
        assert!(RdpConfig::from_cli(args).is_err());

        let mut args = sample_args();
        args.width = 100;
        assert!(RdpConfig::from_cli(args).is_err());
    }
}
