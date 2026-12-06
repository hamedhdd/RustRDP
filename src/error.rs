use thiserror::Error;

/// Unified error type for the pure-Rust RDP client.
#[derive(Debug, Error)]
pub enum RdpClientError {
    #[error("invalid configuration: {0}")]
    Config(String),

    #[error("network I/O error: {0}")]
    Io(#[from] std::io::Error),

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
