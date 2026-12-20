//! TLS between the nodes, and towards the clients.
//!
//! Every node holds a certificate and a private key signed by the cluster
//! certificate authority (CA), and the CA certificate. Between the nodes, gRPC
//! is mutual TLS: each side checks the certificate of the other against the
//! CA. The HTTP API is served over TLS too, and its clients (the `minikv`
//! client, the volume heartbeats) trust only the cluster CA.
//!
//! `minikv certs` creates the CA and the node certificates.

use crate::common::{Error, Result};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity, ServerTlsConfig};

/// The PEM files of a node.
#[derive(Clone)]
pub struct NodeTls {
    cert: Vec<u8>,
    key: Vec<u8>,
    ca: Vec<u8>,
}

impl std::fmt::Debug for NodeTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NodeTls")
    }
}

impl NodeTls {
    /// Reads the certificate, the private key and the CA certificate of a
    /// node.
    pub fn load(cert: &Path, key: &Path, ca: &Path) -> Result<Self> {
        Ok(Self {
            cert: read_pem(cert, "certificate")?,
            key: read_pem(key, "private key")?,
            ca: read_pem(ca, "CA certificate")?,
        })
    }

    /// Placeholder files, for tests that do not open a connection.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        Self {
            cert: b"-----BEGIN CERTIFICATE-----".to_vec(),
            key: b"-----BEGIN PRIVATE KEY-----".to_vec(),
            ca: b"-----BEGIN CERTIFICATE-----".to_vec(),
        }
    }

    /// gRPC server: presents the node certificate and requires a client
    /// certificate signed by the CA.
    pub fn grpc_server(&self) -> ServerTlsConfig {
        ServerTlsConfig::new()
            .identity(Identity::from_pem(&self.cert, &self.key))
            .client_ca_root(Certificate::from_pem(&self.ca))
    }

    /// gRPC client: trusts the CA and presents the node certificate.
    pub fn grpc_client(&self) -> ClientTlsConfig {
        ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(&self.ca))
            .identity(Identity::from_pem(&self.cert, &self.key))
    }

    /// HTTP server: presents the node certificate. HTTP clients authenticate
    /// with the token, not with a certificate.
    pub async fn http_server(&self) -> Result<axum_server::tls_rustls::RustlsConfig> {
        axum_server::tls_rustls::RustlsConfig::from_pem(self.cert.clone(), self.key.clone())
            .await
            .map_err(|e| Error::InvalidConfig(format!("TLS certificate or key: {}", e)))
    }

    /// HTTPS client that trusts the CA.
    pub fn https_client(&self, timeout: Duration) -> Result<reqwest::Client> {
        https_client(&self.ca, timeout)
    }
}

/// HTTPS client that trusts only the CA in `ca_pem`.
pub fn https_client(ca_pem: &[u8], timeout: Duration) -> Result<reqwest::Client> {
    let ca = reqwest::Certificate::from_pem(ca_pem)
        .map_err(|e| Error::InvalidConfig(format!("CA certificate: {}", e)))?;
    reqwest::Client::builder()
        .tls_built_in_root_certs(false)
        .add_root_certificate(ca)
        .timeout(timeout)
        .build()
        .map_err(|e| Error::InvalidConfig(format!("HTTPS client: {}", e)))
}

/// Reads a PEM file, and fails with the file name when it cannot.
pub fn read_pem(path: &Path, what: &str) -> Result<Vec<u8>> {
    let content = std::fs::read(path)
        .map_err(|e| Error::InvalidConfig(format!("{} {}: {}", what, path.display(), e)))?;
    if !content.starts_with(b"-----BEGIN ") {
        return Err(Error::InvalidConfig(format!(
            "{} {} is not a PEM file",
            what,
            path.display()
        )));
    }
    Ok(content)
}

/// rustls needs one crypto provider for the whole process. minikv uses ring,
/// which tonic and reqwest use too.
// rustls deprecates its ring provider because ring has no post-quantum key
// exchange. The other provider, aws-lc-rs, builds a large C library; the
// trade-off is kept until tonic and reqwest move to it.
#[allow(deprecated)]
pub fn install_crypto_provider() {
    // Fails only when a provider is already installed, which is what we want.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

static GRPC_CLIENT_TLS: OnceLock<ClientTlsConfig> = OnceLock::new();

/// Sets the TLS of every gRPC connection that this process opens to another
/// node. A coordinator calls it at startup.
pub fn set_grpc_client_tls(tls: ClientTlsConfig) {
    let _ = GRPC_CLIENT_TLS.set(tls);
}

/// Endpoint of a node's gRPC address, given as `host:port` or as a URL. Once
/// [`set_grpc_client_tls`] has run, the endpoint is `https` with that TLS,
/// whatever scheme the address names; before, it is plain `http`, which only
/// tests of a single process use.
pub fn grpc_endpoint(addr: &str) -> std::result::Result<Endpoint, tonic::transport::Error> {
    let addr = addr.trim();
    let host_port = addr
        .strip_prefix("http://")
        .or_else(|| addr.strip_prefix("https://"))
        .unwrap_or(addr);
    match GRPC_CLIENT_TLS.get() {
        Some(tls) => {
            Endpoint::from_shared(format!("https://{}", host_port))?.tls_config(tls.clone())
        }
        None => Endpoint::from_shared(format!("http://{}", host_port)),
    }
}
