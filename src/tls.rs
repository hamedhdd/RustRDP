use tokio::net::TcpStream;

use crate::error::{RdpClientError, Result};

/// Upgraded pure-Rust TLS stream (backed by `rustls` via `ironrdp-tls`).
pub type RdpTlsStream = ironrdp_tls::TlsStream<TcpStream>;

/// Result of a TLS upgrade containing the encrypted stream and the server's DER-encoded public key
/// (required by CredSSP/NLA channel binding).
pub struct TlsUpgradeResult {
    pub stream: RdpTlsStream,
    pub server_public_key: Vec<u8>,
}

/// Upgrades a plain TCP stream to TLS using `rustls` and extracts the server's public key.
pub async fn upgrade_to_tls(stream: TcpStream, server_name: &str) -> Result<TlsUpgradeResult> {
    let (tls_stream, cert) = ironrdp_tls::upgrade(stream, server_name)
        .await
        .map_err(|e| RdpClientError::Tls(e.to_string()))?;

    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&cert)
        .ok_or_else(|| {
            RdpClientError::Tls("failed to extract SubjectPublicKeyInfo from server certificate".into())
        })?
        .to_vec();

    Ok(TlsUpgradeResult {
        stream: tls_stream,
        server_public_key,
    })
}
