use sha2::{Digest, Sha256};
use tokio::net::TcpStream;

use crate::error::{RdpClientError, Result};

/// Upgraded pure-Rust TLS stream (backed by `rustls` via `ironrdp-tls`).
pub type RdpTlsStream = ironrdp_tls::TlsStream<TcpStream>;

/// Verified metadata extracted from the remote RDP server's X.509 certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCertInfo {
    /// Uppercase colon-delimited SHA-256 fingerprint of the DER-encoded leaf certificate.
    pub sha256_fingerprint: String,
    /// Raw DER certificate byte length.
    pub der_len: usize,
}

/// Result of a TLS upgrade containing the encrypted stream, server public key
/// (required by CredSSP/NLA channel binding), and leaf certificate fingerprint.
pub struct TlsUpgradeResult {
    pub stream: RdpTlsStream,
    pub server_public_key: Vec<u8>,
    pub cert_info: ServerCertInfo,
}

/// Computes an uppercase colon-separated SHA-256 fingerprint (`AA:BB:CC:...`) from raw DER bytes.
pub fn format_sha256_fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    let mut out = String::with_capacity(digest.len() * 3 - 1);
    for (idx, byte) in digest.iter().enumerate() {
        if idx > 0 {
            out.push(':');
        }
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02X}");
    }
    out
}

/// Checks whether a server certificate fingerprint matches a trusted fingerprint (case-insensitive).
pub fn fingerprint_matches(trusted: &str, actual: &str) -> bool {
    let norm = |s: &str| {
        s.chars()
            .filter(|c| !matches!(c, ':' | ' ' | '-'))
            .map(|c| c.to_ascii_uppercase())
            .collect::<String>()
    };
    !trusted.trim().is_empty() && norm(trusted) == norm(actual)
}

/// Upgrades a plain TCP stream to TLS using `rustls` and extracts the server's public key
/// and SHA-256 certificate fingerprint.
pub async fn upgrade_to_tls(stream: TcpStream, server_name: &str) -> Result<TlsUpgradeResult> {
    let (tls_stream, cert) = ironrdp_tls::upgrade(stream, server_name)
        .await
        .map_err(|e| RdpClientError::Tls(e.to_string()))?;

    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&cert)
        .ok_or_else(|| {
            RdpClientError::Tls(
                "failed to extract SubjectPublicKeyInfo from server certificate".into(),
            )
        })?
        .to_vec();

    let cert_info = ServerCertInfo {
        sha256_fingerprint: format_sha256_fingerprint(&server_public_key),
        der_len: server_public_key.len(),
    };

    Ok(TlsUpgradeResult {
        stream: tls_stream,
        server_public_key,
        cert_info,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sha256_fingerprint_consistently() {
        let fp = format_sha256_fingerprint(b"RustRDP-cert-test");
        assert_eq!(fp.split(':').count(), 32);
        assert!(fp.chars().all(|c| c == ':' || c.is_ascii_hexdigit()));
        assert!(fingerprint_matches(&fp, &fp.to_lowercase()));
        assert!(fingerprint_matches(&fp.replace(':', ""), &fp));
        assert!(!fingerprint_matches("00:11:22", &fp));
    }
}
