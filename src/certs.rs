//! The certificate authority (CA) of a cluster, and the node certificates it
//! signs. `minikv certs` writes them to files.
//!
//! Every node certificate is valid both for serving (TLS server) and for
//! calling the other nodes (TLS client), for its name and for localhost,
//! 127.0.0.1 and ::1. The certificates are valid for five years.

use crate::common::{Error, Result};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use std::time::{Duration, SystemTime};

const VALIDITY: Duration = Duration::from_secs(5 * 365 * 24 * 3600);
const CA_NAME: &str = "minikv cluster CA";

/// A CA: its certificate and its key.
pub struct Authority {
    cert: rcgen::Certificate,
    key: KeyPair,
}

/// A node certificate and its key, in PEM.
pub struct NodeCertificate {
    pub cert_pem: String,
    pub key_pem: String,
}

fn cert_error(e: rcgen::Error) -> Error {
    Error::Internal(format!("certificate: {}", e))
}

fn validity(params: &mut CertificateParams) {
    let now = SystemTime::now();
    params.not_before = now.into();
    params.not_after = (now + VALIDITY).into();
}

fn ca_params() -> Result<CertificateParams> {
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(cert_error)?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, CA_NAME);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    validity(&mut params);
    Ok(params)
}

impl Authority {
    /// A new CA, with a new key.
    pub fn generate() -> Result<Self> {
        let key = KeyPair::generate().map_err(cert_error)?;
        let cert = ca_params()?.self_signed(&key).map_err(cert_error)?;
        Ok(Self { cert, key })
    }

    /// The CA of an existing key, to sign more node certificates. Its
    /// certificate has the same name and key as the one written with the key,
    /// so the nodes that trust that one trust the new certificates too.
    pub fn from_key_pem(key_pem: &str) -> Result<Self> {
        let key = KeyPair::from_pem(key_pem).map_err(cert_error)?;
        let cert = ca_params()?.self_signed(&key).map_err(cert_error)?;
        Ok(Self { cert, key })
    }

    pub fn cert_pem(&self) -> String {
        self.cert.pem()
    }

    pub fn key_pem(&self) -> String {
        self.key.serialize_pem()
    }

    /// A certificate for the node reached as `name`, a host name or an IP
    /// address.
    pub fn node_certificate(&self, name: &str) -> Result<NodeCertificate> {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        {
            return Err(Error::InvalidConfig(format!(
                "{:?} is not a host name or an IP address",
                name
            )));
        }
        let mut names = vec![name.to_string()];
        for local in ["localhost", "127.0.0.1", "::1"] {
            if local != name {
                names.push(local.to_string());
            }
        }
        let mut params = CertificateParams::new(names).map_err(cert_error)?;
        params.distinguished_name.push(DnType::CommonName, name);
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        validity(&mut params);
        let key = KeyPair::generate().map_err(cert_error)?;
        let cert = params
            .signed_by(&key, &self.cert, &self.key)
            .map_err(cert_error)?;
        Ok(NodeCertificate {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_names_must_be_host_names_or_addresses() {
        let ca = Authority::generate().unwrap();
        assert!(ca.node_certificate("coord-1").is_ok());
        assert!(ca.node_certificate("10.0.0.7").is_ok());
        assert!(ca.node_certificate("../etc/passwd").is_err());
        assert!(ca.node_certificate("").is_err());
    }
}
