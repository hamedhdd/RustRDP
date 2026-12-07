use std::error::Error as StdError;
use std::io::ErrorKind as IoErrorKind;

use ironrdp::connector::ConnectorErrorKind;
use thiserror::Error;

/// Unified error type for the pure-Rust RDP client.
#[derive(Debug, Error)]
pub enum RdpClientError {
    #[error("invalid configuration: {0}")]
    Config(String),

    #[error("network I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("connection timed out: {0}")]
    Timeout(String),

    #[error("TLS handshake or certificate error: {0}")]
    Tls(String),

    #[error("untrusted server certificate for {host} (SHA-256: {actual_fingerprint})")]
    UntrustedCertificate {
        host: String,
        expected_fingerprint: Option<String>,
        actual_fingerprint: String,
    },

    #[error("RDP connection handshake failed: {0}")]
    Connector(#[from] ironrdp::connector::ConnectorError),

    #[error("RDP active session error: {0}")]
    Session(#[from] ironrdp::session::SessionError),

    #[error("windowing or rendering error: {0}")]
    Window(String),

    #[error("image export error: {0}")]
    Image(#[from] image::ImageError),
}

pub type Result<T> = std::result::Result<T, RdpClientError>;

/// High-level failure category used by the UI to choose appropriate recovery actions
/// (e.g., inline credential re-entry vs. network reconnect/retry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionErrorCategory {
    Authentication,
    Network,
    Tls,
    Protocol,
}

/// Structured, user-friendly error presentation derived from `RdpClientError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionErrorInfo {
    pub category: ConnectionErrorCategory,
    pub title: String,
    pub message: String,
    pub technical_detail: String,
}

impl ConnectionErrorInfo {
    /// Returns `true` if automatic background reconnection makes sense for this error
    /// (true for transient network drops after a session was active, never for bad credentials).
    pub fn is_auto_reconnectable(&self) -> bool {
        matches!(self.category, ConnectionErrorCategory::Network)
    }

    pub fn simple(
        category: ConnectionErrorCategory,
        title: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let msg = message.into();
        Self {
            category,
            title: title.into(),
            technical_detail: msg.clone(),
            message: msg,
        }
    }
}

/// Walks the entire `std::error::Error::source()` chain so inner `sspi::Error` / `io::Error`
/// causes (which `ironrdp`'s top-level `Display` omits) are preserved in diagnostics.
pub fn format_error_chain(err: &dyn StdError) -> String {
    let mut parts = vec![err.to_string()];
    let mut current = err.source();
    while let Some(src) = current {
        let s = src.to_string();
        if !s.is_empty() && parts.last().map(|p| p != &s).unwrap_or(true) {
            parts.push(s);
        }
        current = src.source();
    }
    parts.join(" — ")
}

/// Classifies any `RdpClientError` into a clear, actionable `ConnectionErrorInfo` for the UI.
pub fn classify_connection_error(err: &RdpClientError, target_addr: &str) -> ConnectionErrorInfo {
    let detail = format_error_chain(err);
    let lower = detail.to_ascii_lowercase();

    match err {
        RdpClientError::Timeout(phase) => ConnectionErrorInfo {
            category: ConnectionErrorCategory::Network,
            title: "Connection timed out".to_owned(),
            message: format!(
                "The remote PC ({target_addr}) did not respond in time during {phase}. Check the address, port, VPN, or firewall rules."
            ),
            technical_detail: detail,
        },
        RdpClientError::Io(io_err) => classify_io_error(io_err, target_addr, detail),
        RdpClientError::Tls(_) => {
            if lower.contains("timed out") || lower.contains("timeout") {
                ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Network,
                    title: "Connection timed out".to_owned(),
                    message: format!(
                        "Timed out during TLS negotiation with {target_addr}. Check your network connection or firewall."
                    ),
                    technical_detail: detail,
                }
            } else if lower.contains("unexpected eof")
                || lower.contains("connection reset")
                || lower.contains("forcibly closed")
            {
                ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Network,
                    title: "Connection closed by server".to_owned(),
                    message: format!(
                        "{target_addr} closed the connection during TLS setup. Confirm Remote Desktop is enabled and accepts TLS/NLA."
                    ),
                    technical_detail: detail,
                }
            } else {
                ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Tls,
                    title: "TLS handshake failed".to_owned(),
                    message: format!(
                        "Could not establish a secure TLS connection with {target_addr}. Check the server's RDP security policy."
                    ),
                    technical_detail: detail,
                }
            }
        }
        RdpClientError::Connector(conn_err) => {
            classify_connector_error(conn_err, target_addr, detail, &lower)
        }
        RdpClientError::Session(_) => {
            if lower.contains("unexpected eof")
                || lower.contains("connection reset")
                || lower.contains("forcibly closed")
                || lower.contains("broken pipe")
                || lower.contains("timed out")
                || lower.contains("connection aborted")
                || lower.contains("network")
            {
                ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Network,
                    title: "Network connection lost".to_owned(),
                    message: format!(
                        "The network connection to {target_addr} was interrupted. Check your internet or VPN connection."
                    ),
                    technical_detail: detail,
                }
            } else {
                ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Protocol,
                    title: "Session ended unexpectedly".to_owned(),
                    message: format!(
                        "The remote desktop session on {target_addr} ended due to a protocol or server error."
                    ),
                    technical_detail: detail,
                }
            }
        }
        RdpClientError::Config(msg) => ConnectionErrorInfo {
            category: ConnectionErrorCategory::Protocol,
            title: "Invalid connection settings".to_owned(),
            message: msg.clone(),
            technical_detail: detail,
        },
        _ => ConnectionErrorInfo {
            category: ConnectionErrorCategory::Protocol,
            title: "Connection failed".to_owned(),
            message: format!("Could not complete the connection to {target_addr}."),
            technical_detail: detail,
        },
    }
}

fn classify_io_error(
    io_err: &std::io::Error,
    target_addr: &str,
    detail: String,
) -> ConnectionErrorInfo {
    let lower = detail.to_ascii_lowercase();
    let os_code = io_err.raw_os_error();

    // Windows DNS errors: WSAHOST_NOT_FOUND (11001), WSATRY_AGAIN (11002), WSANO_DATA (11004)
    if matches!(os_code, Some(11001 | 11002 | 11004))
        || lower.contains("no such host")
        || lower.contains("failed to lookup address")
        || lower.contains("name or service not known")
    {
        return ConnectionErrorInfo {
            category: ConnectionErrorCategory::Network,
            title: "Host not found".to_owned(),
            message: format!(
                "Could not resolve the server address \"{target_addr}\". Check the hostname spelling and DNS/VPN settings."
            ),
            technical_detail: detail,
        };
    }

    match io_err.kind() {
        IoErrorKind::ConnectionRefused => ConnectionErrorInfo {
            category: ConnectionErrorCategory::Network,
            title: "Connection refused".to_owned(),
            message: format!(
                "{target_addr} actively refused the connection. Verify that Remote Desktop is enabled and listening on this port."
            ),
            technical_detail: detail,
        },
        IoErrorKind::TimedOut => ConnectionErrorInfo {
            category: ConnectionErrorCategory::Network,
            title: "Connection timed out".to_owned(),
            message: format!(
                "Could not reach {target_addr} before timing out. Check the IP address, port, VPN, or Windows Firewall."
            ),
            technical_detail: detail,
        },
        IoErrorKind::ConnectionReset
        | IoErrorKind::ConnectionAborted
        | IoErrorKind::BrokenPipe
        | IoErrorKind::UnexpectedEof => ConnectionErrorInfo {
            category: ConnectionErrorCategory::Network,
            title: "Connection interrupted".to_owned(),
            message: format!(
                "The network connection to {target_addr} was closed or reset unexpectedly."
            ),
            technical_detail: detail,
        },
        _ => {
            // Windows WSAENETUNREACH (10051), WSAEHOSTUNREACH (10065), WSAEHOSTDOWN (10064)
            if matches!(os_code, Some(10051 | 10064 | 10065)) || lower.contains("unreachable") {
                ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Network,
                    title: "Server unreachable".to_owned(),
                    message: format!(
                        "No network route to {target_addr}. Check your internet connection, local subnet, or VPN."
                    ),
                    technical_detail: detail,
                }
            } else {
                ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Network,
                    title: "Network error".to_owned(),
                    message: format!(
                        "Could not connect to {target_addr} due to a network error. Verify the address and connectivity."
                    ),
                    technical_detail: detail,
                }
            }
        }
    }
}

fn classify_connector_error(
    conn_err: &ironrdp::connector::ConnectorError,
    target_addr: &str,
    detail: String,
    lower: &str,
) -> ConnectionErrorInfo {
    match &conn_err.kind {
        ConnectorErrorKind::AccessDenied => ConnectionErrorInfo {
            category: ConnectionErrorCategory::Authentication,
            title: "Access denied".to_owned(),
            message: "The username, password, or domain was rejected, or this account is not authorized for Remote Desktop access on the target PC.".to_owned(),
            technical_detail: detail,
        },
        ConnectorErrorKind::Credssp(sspi_err) => {
            let sspi_text = format!("{sspi_err:?} {sspi_err}").to_ascii_lowercase();
            let message = if sspi_text.contains("c0000234") || sspi_text.contains("locked") {
                "This user account is currently locked out on the remote PC or domain."
            } else if sspi_text.contains("c0000071")
                || sspi_text.contains("c0000224")
                || sspi_text.contains("expired")
            {
                "The account password has expired or must be changed before signing in remotely."
            } else if sspi_text.contains("c0000072") || sspi_text.contains("disabled") {
                "This user account is disabled on the remote PC."
            } else if sspi_text.contains("c000006e") || sspi_text.contains("restriction") {
                "Sign-in failed due to an account restriction (check Remote Desktop Users group membership or blank-password policy)."
            } else if sspi_text.contains("logondenied")
                || sspi_text.contains("logon_denied")
                || sspi_text.contains("c000006d")
                || sspi_text.contains("unknowncredentials")
                || sspi_text.contains("nocredentials")
                || sspi_text.contains("incompletecredentials")
                || sspi_text.contains("bad")
                || sspi_text.contains("invalid")
            {
                "Invalid username, password, or domain. Check your credentials and try again."
            } else {
                "CredSSP / NLA authentication was rejected by the remote PC. Verify your username, password, and domain."
            };
            ConnectionErrorInfo {
                category: ConnectionErrorCategory::Authentication,
                title: "Sign-in failed".to_owned(),
                message: message.to_owned(),
                technical_detail: detail,
            }
        }
        ConnectorErrorKind::Negotiation(_) => ConnectionErrorInfo {
            category: ConnectionErrorCategory::Protocol,
            title: "Security negotiation failed".to_owned(),
            message: format!(
                "{target_addr} rejected the requested RDP security protocol. Try switching Security mode between Auto, NLA, and TLS in the PC profile."
            ),
            technical_detail: detail,
        },
        _ => {
            // Many Windows RDP servers abruptly close the TLS connection (UnexpectedEof / ConnectionReset)
            // during CredSSP/NLA right after receiving bad NTLM credentials.
            let is_credssp_eof = (lower.contains("read frame by hint")
                || lower.contains("credssp")
                || lower.contains("earlyuserauth")
                || lower.contains("ntlm"))
                && (lower.contains("unexpected eof")
                    || lower.contains("unexpected end of file")
                    || lower.contains("connection reset")
                    || lower.contains("forcibly closed")
                    || lower.contains("connection aborted"));

            if is_credssp_eof
                || lower.contains("logon denied")
                || lower.contains("access denied")
                || lower.contains("c000006d")
                || lower.contains("invalid credentials")
            {
                return ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Authentication,
                    title: "Sign-in failed".to_owned(),
                    message: "The remote PC closed the authentication handshake. This usually means the username, password, or domain is incorrect, or NLA rejected the account.".to_owned(),
                    technical_detail: detail,
                };
            }

            if lower.contains("timed out") || lower.contains("timeout") {
                return ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Network,
                    title: "Connection timed out".to_owned(),
                    message: format!(
                        "Timed out while communicating with {target_addr}. Check your network connection or firewall."
                    ),
                    technical_detail: detail,
                };
            }

            if lower.contains("connection refused")
                || lower.contains("connection reset")
                || lower.contains("forcibly closed")
                || lower.contains("unexpected eof")
                || lower.contains("broken pipe")
                || lower.contains("unreachable")
                || lower.contains("no such host")
            {
                return ConnectionErrorInfo {
                    category: ConnectionErrorCategory::Network,
                    title: "Network connection error".to_owned(),
                    message: format!(
                        "The connection to {target_addr} was interrupted during handshake. Check network reachability and Remote Desktop status."
                    ),
                    technical_detail: detail,
                };
            }

            ConnectionErrorInfo {
                category: ConnectionErrorCategory::Protocol,
                title: "RDP handshake failed".to_owned(),
                message: format!("Could not complete the RDP handshake with {target_addr}."),
                technical_detail: detail,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_access_denied_as_authentication_error() {
        let conn_err =
            ironrdp::connector::ConnectorError::new("CredSSP", ConnectorErrorKind::AccessDenied);
        let err = RdpClientError::Connector(conn_err);
        let info = classify_connection_error(&err, "10.0.0.5:3389");
        assert_eq!(info.category, ConnectionErrorCategory::Authentication);
        assert!(!info.is_auto_reconnectable());
        assert!(info.message.to_ascii_lowercase().contains("username"));
    }

    #[test]
    fn classifies_credssp_eof_as_authentication_error() {
        let io = std::io::Error::new(IoErrorKind::UnexpectedEof, "unexpected end of file");
        let conn_err = ironrdp::connector::ConnectorError::new(
            "read frame by hint",
            ConnectorErrorKind::Custom,
        )
        .with_source(io);
        let err = RdpClientError::Connector(conn_err);
        let info = classify_connection_error(&err, "10.0.0.5:3389");
        assert_eq!(info.category, ConnectionErrorCategory::Authentication);
        assert!(info.technical_detail.contains("unexpected end of file"));
    }

    #[test]
    fn classifies_network_refused_and_timeout_errors() {
        let refused = RdpClientError::Io(std::io::Error::new(
            IoErrorKind::ConnectionRefused,
            "connection refused",
        ));
        let info_ref = classify_connection_error(&refused, "10.0.0.5:3389");
        assert_eq!(info_ref.category, ConnectionErrorCategory::Network);
        assert_eq!(info_ref.title, "Connection refused");
        assert!(info_ref.is_auto_reconnectable());

        let timeout = RdpClientError::Timeout("TCP connect".to_owned());
        let info_to = classify_connection_error(&timeout, "10.0.0.5:3389");
        assert_eq!(info_to.category, ConnectionErrorCategory::Network);
        assert_eq!(info_to.title, "Connection timed out");
    }

    #[test]
    fn classifies_dns_host_not_found_as_network_error() {
        let dns_err = RdpClientError::Io(std::io::Error::from_raw_os_error(11001));
        let info = classify_connection_error(&dns_err, "bad-host.invalid:3389");
        assert_eq!(info.category, ConnectionErrorCategory::Network);
        assert_eq!(info.title, "Host not found");
        assert!(info.is_auto_reconnectable());
    }
}
