//! TLS for HTTPS interception: a local CA that signs a leaf certificate for each intercepted
//! host, and the client side that record mode uses to reach the real HTTPS server. Also the
//! upstream TLS that database and cache proxies use when their URL asks for it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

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

use crate::{ProxyError, lock};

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

    /// The TLS configuration that presents a leaf for `host`, signed by this CA. It offers
    /// ALPN `h2` only when `h2` is set: in record mode, only when the upstream speaks it too.
    pub(crate) fn server_config(
        &self,
        host: &str,
        h2: bool,
    ) -> Result<Arc<ServerConfig>, ProxyError> {
        let base = {
            let mut leaves = lock(&self.leaves);
            if let Some(config) = leaves.get(host) {
                Arc::clone(config)
            } else {
                let config = Arc::new(self.leaf_config(&[host], b"http/1.1")?);
                if leaves.len() >= MAX_LEAVES {
                    leaves.clear();
                }
                leaves.insert(host.to_owned(), Arc::clone(&config));
                config
            }
        };
        if !h2 {
            return Ok(base);
        }
        let mut config = (*base).clone();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    /// A new leaf for `hosts`, with the one ALPN protocol `alpn`.
    fn leaf_config(&self, hosts: &[&str], alpn: &[u8]) -> Result<ServerConfig, ProxyError> {
        let key = KeyPair::generate()?;
        let names: Vec<String> = hosts.iter().map(|host| (*host).to_owned()).collect();
        let mut params = CertificateParams::new(names)?;
        params.distinguished_name.push(DnType::CommonName, hosts[0]);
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
        config.alpn_protocols = vec![alpn.to_vec()];
        Ok(config)
    }
}

/// TLS for an app that turns TLS on in code and so asks the Postgres proxy on loopback for it.
/// The first app that asks makes the leaf, because most apps never do.
pub struct LoopbackTls {
    ca: Arc<Ca>,
    acceptor: Mutex<Option<TlsAcceptor>>,
}

impl LoopbackTls {
    #[must_use]
    pub fn new(ca: Arc<Ca>) -> Self {
        Self { ca, acceptor: Mutex::new(None) }
    }

    pub(crate) fn acceptor(&self) -> Result<TlsAcceptor, ProxyError> {
        let mut made = lock(&self.acceptor);
        if let Some(acceptor) = &*made {
            return Ok(acceptor.clone());
        }
        // Node checks the name `localhost` when it connects to an IP address.
        let config = self.ca.leaf_config(&["127.0.0.1", "localhost"], b"postgresql")?;
        Ok(made.insert(TlsAcceptor::from(Arc::new(config))).clone())
    }
}

/// Opens TLS to a real server, checked against the Mozilla roots and, when `extra` is set, the
/// CAs of `[proxy] upstream_ca`. With `h2` it offers ALPN `h2` only, and the caller checks that
/// the server picked it.
pub(crate) async fn connect_tls(
    tcp: TcpStream,
    host: &str,
    extra: Option<&HttpUpstreamTls>,
    h2: bool,
) -> Result<TlsStream<TcpStream>, ProxyError> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    let config = match extra {
        Some(extra) => Arc::clone(&extra.config),
        None => CONFIG
            .get_or_init(|| client_config(None).map(Arc::new).map_err(|err| err.to_string()))
            .clone()
            .map_err(ProxyError::Tls)?,
    };
    let config = if h2 {
        let mut config = (*config).clone();
        config.alpn_protocols = vec![b"h2".to_vec()];
        Arc::new(config)
    } else {
        config
    };
    let name = ServerName::try_from(host.to_owned()).map_err(tls_err)?;
    Ok(TlsConnector::from(config).connect(name, tcp).await?)
}

/// The trust for HTTPS upstreams of the HTTP proxy: the Mozilla roots plus the private CAs of
/// `[proxy] upstream_ca`.
pub struct HttpUpstreamTls {
    config: Arc<ClientConfig>,
}

impl std::fmt::Debug for HttpUpstreamTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HttpUpstreamTls")
    }
}

impl HttpUpstreamTls {
    /// # Errors
    /// `extra_ca_pem` holds no certificate or a bad one. A wrong file is an error at start
    /// and never a silent fall back to the public roots.
    pub fn new(extra_ca_pem: &[u8]) -> Result<Self, ProxyError> {
        Ok(Self { config: Arc::new(client_config(Some(extra_ca_pem))?) })
    }
}

/// Adds every certificate of `pem` to `roots`. Fails when the PEM holds none.
fn add_pem_roots(roots: &mut RootCertStore, pem: &[u8]) -> Result<(), ProxyError> {
    let mut added = 0;
    for cert in rustls_pemfile::certs(&mut &pem[..]) {
        roots.add(cert.map_err(tls_err)?).map_err(tls_err)?;
        added += 1;
    }
    if added == 0 {
        return Err(ProxyError::Tls("the CA file holds no certificate".into()));
    }
    Ok(())
}

fn client_config(extra_ca_pem: Option<&[u8]>) -> Result<ClientConfig, ProxyError> {
    let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    if let Some(pem) = extra_ca_pem {
        add_pem_roots(&mut roots, pem)?;
    }
    let mut config = trusting(roots)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// A client configuration that trusts `roots` and sends no client certificate.
fn trusting(roots: RootCertStore) -> Result<ClientConfig, ProxyError> {
    Ok(ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(tls_err)?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// TLS from a proxy to a real database or cache server.
pub struct UpstreamTls {
    config: Arc<ClientConfig>,
    name: ServerName<'static>,
    /// False for Postgres `sslmode=prefer`: a server without TLS gets plaintext.
    pub(crate) required: bool,
    /// The setting that asks for TLS and its remedy, when it is not the URL of the server.
    pub(crate) required_by: Option<&'static str>,
    /// The certificate of the server is checked.
    pub(crate) verifies: bool,
}

impl std::fmt::Debug for UpstreamTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UpstreamTls({:?})", self.name)
    }
}

impl UpstreamTls {
    /// TLS to `host`, checked against the Mozilla roots (a slim image has no system roots), the
    /// system roots, and the CA certificates in `extra_ca_pem`.
    ///
    /// # Errors
    /// `host` is not a valid server name, or the PEM holds no certificate.
    pub fn new(host: &str, extra_ca_pem: Option<&[u8]>) -> Result<Self, ProxyError> {
        let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // Unreadable system certificates are skipped: the remaining roots still verify.
        let system = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(system.certs);
        if let Some(pem) = extra_ca_pem {
            add_pem_roots(&mut roots, pem)?;
        }
        Self::with_config(host, trusting(roots)?, true)
    }

    fn with_config(host: &str, config: ClientConfig, verifies: bool) -> Result<Self, ProxyError> {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let name = ServerName::try_from(host.to_owned()).map_err(tls_err)?;
        Ok(Self { config: Arc::new(config), name, required: true, required_by: None, verifies })
    }

    /// The same TLS, but a server that offers none gets plaintext, as with `sslmode=prefer`.
    #[must_use]
    pub fn optional(mut self) -> Self {
        self.required = false;
        self
    }

    /// The same TLS. When the server offers none, the error says `why` instead of only "required".
    #[must_use]
    pub fn required_by(mut self, why: &'static str) -> Self {
        self.required_by = Some(why);
        self
    }

    /// TLS to `host` that accepts any server certificate. This is the equivalent of
    /// `TrustServerCertificate=True`: use it only when the app itself skips the check.
    ///
    /// # Errors
    /// `host` is not a valid server name, or the TLS versions do not load.
    pub fn trust_any(host: &str) -> Result<Self, ProxyError> {
        Self::unverified(host, &[&rustls::version::TLS12])
    }

    /// TLS to `host` that encrypts and does not check the certificate, as `sslmode=require` does.
    ///
    /// # Errors
    /// See [`Self::trust_any`].
    pub fn encrypt_only(host: &str) -> Result<Self, ProxyError> {
        Self::unverified(host, rustls::DEFAULT_VERSIONS)
    }

    fn unverified(
        host: &str,
        versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> Result<Self, ProxyError> {
        let verifier = Arc::new(crate::tls_trust::TrustAny::new(provider()));
        let config = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(versions)
            .map_err(tls_err)?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Self::with_config(host, config, false)
    }

    /// Runs the TLS handshake on an open upstream stream: a socket, or for SQL Server a socket
    /// that wraps the handshake in TDS packets.
    pub(crate) async fn connect<S>(&self, tcp: S) -> Result<TlsStream<S>, ProxyError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let connector = TlsConnector::from(Arc::clone(&self.config));
        Ok(connector.connect(self.name.clone(), tcp).await?)
    }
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
