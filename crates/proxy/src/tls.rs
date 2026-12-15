//! TLS for HTTPS interception: a local CA that signs a leaf certificate for each intercepted
//! host, and the client side that record mode uses to reach the real HTTPS server.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use time::{Duration, OffsetDateTime};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::ProxyError;

/// Leaf configurations kept per CA. A process that sees more hosts starts the cache again.
const MAX_LEAVES: usize = 1024;
/// Leaf lifetime in days. Apple platforms refuse TLS leaves valid for more than 825 days, even
/// under a local root.
const LEAF_DAYS: i64 = 365;

/// The interception CA: its signing key and the leaf configuration made for each host.
pub struct Ca {
    issuer: Issuer<'static, KeyPair>,
    leaves: Mutex<HashMap<String, Arc<ServerConfig>>>,
}

/// A new CA in PEM, for `.reproit/ca.pem` and the CA bundle that the app trusts.
pub struct GeneratedCa {
    pub cert_pem: String,
    pub key_pem: String,
}

impl Ca {
    /// Makes a new self-signed CA.
    ///
    /// # Errors
    /// Key generation or signing failed.
    pub fn generate() -> Result<GeneratedCa, ProxyError> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(Vec::<String>::new())?;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.distinguished_name.push(DnType::CommonName, "Repro It local CA");
        let now = OffsetDateTime::now_utc();
        params.not_before = now - Duration::days(1);
        params.not_after = now + Duration::days(3650);
        let cert = params.self_signed(&key)?;
        Ok(GeneratedCa { cert_pem: cert.pem(), key_pem: key.serialize_pem() })
    }

    /// Loads a CA from its certificate and key.
    ///
    /// # Errors
    /// The PEM text is not a certificate or a private key.
    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self, ProxyError> {
        let key = KeyPair::from_pem(key_pem)?;
        let issuer = Issuer::from_ca_cert_pem(cert_pem, key)?;
        Ok(Self { issuer, leaves: Mutex::new(HashMap::new()) })
    }

    /// A TLS acceptor that presents a leaf for `host`, signed by this CA.
    pub(crate) fn acceptor(&self, host: &str) -> Result<TlsAcceptor, ProxyError> {
        let mut leaves = self.leaves.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(config) = leaves.get(host) {
            return Ok(TlsAcceptor::from(Arc::clone(config)));
        }
        let config = Arc::new(self.leaf_config(host)?);
        if leaves.len() >= MAX_LEAVES {
            leaves.clear();
        }
        leaves.insert(host.to_owned(), Arc::clone(&config));
        Ok(TlsAcceptor::from(config))
    }

    fn leaf_config(&self, host: &str) -> Result<ServerConfig, ProxyError> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![host.to_owned()])?;
        params.distinguished_name.push(DnType::CommonName, host);
        params.key_usages =
            vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        let now = OffsetDateTime::now_utc();
        params.not_before = now - Duration::days(1);
        params.not_after = now + Duration::days(LEAF_DAYS);
        let cert = params.signed_by(&key, &self.issuer)?;
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(tls_err)?
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key_der)
            .map_err(tls_err)?;
        // The proxy speaks HTTP/1.1 only, so a client must not pick HTTP/2.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(config)
    }
}

/// Opens TLS to a real server, checked against the Mozilla roots.
pub(crate) async fn connect_tls(
    tcp: TcpStream,
    host: &str,
) -> Result<TlsStream<TcpStream>, ProxyError> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    let config = CONFIG
        .get_or_init(|| client_config().map(Arc::new).map_err(|err| err.to_string()))
        .clone()
        .map_err(ProxyError::Tls)?;
    let name = ServerName::try_from(host.to_owned()).map_err(tls_err)?;
    Ok(TlsConnector::from(config).connect(name, tcp).await?)
}

fn client_config() -> Result<ClientConfig, ProxyError> {
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(tls_err)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// An explicit provider, so a second rustls provider elsewhere in the process cannot make the
/// default ambiguous.
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

impl From<rcgen::Error> for ProxyError {
    fn from(err: rcgen::Error) -> Self {
        Self::Cert(err.to_string())
    }
}

fn tls_err(err: impl std::fmt::Display) -> ProxyError {
    ProxyError::Tls(err.to_string())
}
