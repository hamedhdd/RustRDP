use core::future::Future;
use core::pin::Pin;

use ironrdp::connector::sspi::generator::NetworkRequest;
use ironrdp::connector::{general_err, ConnectorResult};
use ironrdp_tokio::AsyncNetworkClient;
use tracing::warn;

/// Minimal `AsyncNetworkClient` implementation for CredSSP.
///
/// Standard NTLM over CredSSP does not require external KDC HTTP requests.
/// If Kerberos KDC proxy requests are ever emitted, this returns a clear unsupported error
/// instead of silently hanging.
#[derive(Debug, Default)]
pub struct DirectNetworkClient;

impl AsyncNetworkClient for DirectNetworkClient {
    fn send<'a>(
        &'a mut self,
        network_request: &'a NetworkRequest,
    ) -> Pin<Box<dyn Future<Output = ConnectorResult<Vec<u8>>> + 'a>> {
        let protocol = format!("{:?}", network_request.protocol);
        let url = network_request.url.clone();
        Box::pin(async move {
            warn!(%protocol, %url, "unexpected external network request during CredSSP");
            Err(general_err!(
                "external KDC/network requests are not enabled in direct NLA mode"
            ))
        })
    }
}
