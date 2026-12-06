use std::path::PathBuf;

use clap::{Parser, ValueEnum};

use crate::error::{RdpClientError, Result};

/// Security protocol preference for the RDP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SecurityMode {
    /// Network Level Authentication (CredSSP over TLS).
    Nla,
    /// TLS security without CredSSP.
    Tls,
    /// Negotiate either NLA or TLS automatically.
    Auto,
}

/// Command-line arguments for the pure-Rust RDP client.
#[derive(Debug, Parser)]
#[command(
    name = "rust-rdp-client",
    version,
    about = "Pure-Rust RDP client powered by IronRDP (no Windows mstsc libraries)"
)]
pub struct CliArgs {
    /// Target RDP server hostname or IP address.
    #[arg(short = 'H', long, env = "RDP_HOST")]
    pub host: String,

    /// Target RDP server TCP port.
    #[arg(short = 'P', long, default_value_t = 3389, env = "RDP_PORT")]
    pub port: u16,

    /// Username for authentication.
    #[arg(short = 'u', long, env = "RDP_USERNAME")]
    pub username: String,

    /// Password for authentication.
    #[arg(short = 'p', long, env = "RDP_PASSWORD")]
    pub password: String,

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

    /// Run without opening a GUI window (useful for automated checks or screenshot capture).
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
    pub headless: bool,
    pub screenshot: Option<PathBuf>,
}

impl RdpConfig {
    /// Converts and validates CLI arguments into an `RdpConfig`.
    pub fn from_cli(args: CliArgs) -> Result<Self> {
        if args.host.trim().is_empty() {
            return Err(RdpClientError::Config("host must not be empty".into()));
        }
        if args.width < 200 || args.height < 200 {
            return Err(RdpClientError::Config(
                "desktop dimensions must be at least 200x200".into(),
            ));
        }

        Ok(Self {
            host: args.host,
            port: args.port,
            username: args.username,
            password: args.password,
            domain: args.domain,
            width: args.width,
            height: args.height,
            security: args.security,
            headless: args.headless,
            screenshot: args.screenshot,
        })
    }

    /// Returns the `host:port` socket address string.
    pub fn socket_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_args() -> CliArgs {
        CliArgs {
            host: "192.168.1.50".to_owned(),
            port: 3389,
            username: "alice".to_owned(),
            password: "secret".to_owned(),
            domain: Some("CORP".to_owned()),
            width: 1280,
            height: 720,
            security: SecurityMode::Nla,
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
    fn rejects_empty_host_and_tiny_dimensions() {
        let mut args = sample_args();
        args.host = "   ".to_owned();
        assert!(RdpConfig::from_cli(args).is_err());

        let mut args = sample_args();
        args.width = 100;
        assert!(RdpConfig::from_cli(args).is_err());
    }
}
