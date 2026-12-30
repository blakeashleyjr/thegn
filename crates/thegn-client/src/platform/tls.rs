//! TLS for the native transport (`tls` feature): rustls over an already-dialled
//! TCP stream, verified against the bundled WebPKI roots.
//!
//! There is deliberately no way to skip verification, and the trusted roots are
//! not configurable: a daemon behind a private CA is reached over an SSH
//! forward instead.

use std::sync::{Arc, OnceLock};

use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};

use super::WebOrigin;
use super::native::BoxIo;
use crate::error::ClientError;

/// A client configuration that trusts exactly `roots`.
pub(super) fn config(roots: RootCertStore) -> Result<Arc<ClientConfig>, ClientError> {
    // Ring is pinned explicitly (ring-only policy: never aws-lc), so this does
    // not depend on a process-wide provider having been installed.
    #[expect(
        deprecated,
        reason = "ring-only policy; rustls deprecates ring::default_provider for lacking post-quantum KEMs"
    )]
    let provider = crypto::ring::default_provider();
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| ClientError::Connect(format!("TLS setup: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The configuration every connection uses, built once per process: the root
/// store is not copied for each request, and its session cache lets later
/// requests resume instead of running a full handshake.
pub(super) fn default_config() -> Result<Arc<ClientConfig>, ClientError> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, ClientError>> = OnceLock::new();
    CONFIG
        .get_or_init(|| config(webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect()))
        .clone()
}

/// Run the TLS handshake for `origin` over `io`. The certificate must chain to
/// a trusted root and name the origin's host.
pub(super) async fn connect(
    io: BoxIo,
    origin: &WebOrigin,
    config: Arc<ClientConfig>,
) -> Result<BoxIo, ClientError> {
    // An IPv6 host keeps its brackets in an origin; a certificate name has none.
    let host = origin.host();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let name = ServerName::try_from(host.to_owned())
        .map_err(|_| ClientError::Connect(format!("{host}: not a valid TLS server name")))?;
    let stream = TlsConnector::from(config)
        .connect(name, io)
        .await
        .map_err(|e| ClientError::Connect(format!("{origin}: TLS handshake: {e}")))?;
    Ok(Box::new(stream))
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;
