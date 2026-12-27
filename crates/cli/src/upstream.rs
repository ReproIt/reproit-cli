//! How record mode reaches each real backend: its address, and TLS by the rules of its URL. A
//! value that cannot be used is a warning and never an error. The app then gets the variable
//! unchanged and runs unrecorded, because recording must not stop an app that works.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use reproit_engine::printable;
use reproit_proxy::{HttpUpstreamTls, Mode, ProxyError, UpstreamTls};
use reproit_record::Protocol;

use crate::config::PostgresTls;
use crate::mongo_srv;
use crate::project::Project;
use crate::urls::{DepUrl, parse_dep};

/// Why Postgres needs TLS when only `upstream_ca` asks for it, often for an HTTPS server.
const CA_NEEDS_TLS: &str = "[proxy] upstream_ca requires it. For a server without SSL, set [proxy] \
     postgres_tls = \"prefer\", or add sslmode=disable to the database URL";

/// Reads a variable of the environment of `reproit`.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The `[proxy] upstream_ca` PEM and the HTTP proxy trust built from it.
pub type UpstreamCa = (Option<Vec<u8>>, Option<Arc<HttpUpstreamTls>>);

/// # Errors
/// The file cannot be read or holds no certificate. The user chose it, so this is no fail open.
pub fn upstream_ca(project: &Project) -> Result<UpstreamCa> {
    let ca_pem = (project.config.proxy.upstream_ca.as_ref())
        .map(|path| std::fs::read(project.root.join(path)).context("[proxy] upstream_ca"))
        .transpose()?;
    let tls = ca_pem
        .as_deref()
        .map(|pem| HttpUpstreamTls::new(pem).context("[proxy] upstream_ca"))
        .transpose()?
        .map(Arc::new);
    Ok((ca_pem, tls))
}

/// Says that the app uses the backend in `$name` directly.
fn warn_unrecorded(name: &str, err: &anyhow::Error) {
    let err = format!("{err:#}");
    let err = printable(&err);
    eprintln!("reproit: ${name} is not recorded, and the app uses it directly: {err}");
}

/// The plain one-host URL for a MongoDB URL that names a cluster (`mongodb+srv://` or a host
/// list), pinned to its primary. `None` leaves the variable as it is.
pub async fn pinned_mongo(name: &str, inherited: Env<'_>, ca_pem: Option<&[u8]>) -> Option<String> {
    let url = inherited(name).filter(|url| mongo_srv::needs_pin(url))?;
    let pinned = async {
        let pinned = mongo_srv::pin(&url, &mongo_srv::system_dns()?, ca_pem).await?;
        // A load balancer wants a driver that knows of it, and that driver refuses one host.
        let balanced = DepUrl::parse(&pinned)?.option("loadBalanced");
        ensure!(balanced.as_deref() != Some("true"), "loadBalanced=true cannot be recorded");
        Ok(pinned)
    };
    pinned.await.map_err(|err| warn_unrecorded(name, &err)).ok()
}

/// Record mode for the proxy behind the URL in `name`, or `None` with no URL or a bad one.
pub fn record_mode(
    protocol: Protocol,
    name: &str,
    inherited: Env,
    ca_pem: Option<&[u8]>,
    postgres_tls: Option<PostgresTls>,
) -> Option<Mode> {
    let value = inherited(name)?;
    if protocol == Protocol::Mongo && mongo_srv::needs_pin(&value) {
        return None; // `pinned_mongo` failed and said why.
    }
    let mode = parse_dep(protocol, &value).and_then(|url| {
        let tls = if protocol == Protocol::Postgres {
            let named = url.option("sslrootcert").or_else(|| inherited("PGSSLROOTCERT"));
            let system = named.as_deref() == Some("system");
            let own_ca = if ca_pem.is_none() { root_cert(named) } else { None };
            let roots = match (system, ca_pem, &own_ca) {
                (true, ..) => PgRoots::System,
                (false, Some(_), _) => PgRoots::ProxyCa,
                (false, None, Some(_)) => PgRoots::AppFile,
                (false, None, None) => PgRoots::Public,
            };
            let ca_pem = ca_pem.or(own_ca.as_deref());
            let pgsslmode = inherited("PGSSLMODE");
            let tls_of = |set, roots| postgres_tls_of(&url, set, pgsslmode.as_deref(), roots);
            // Without the CA file, TLS would be optional here.
            let by_ca = postgres_tls.is_none()
                && roots == PgRoots::ProxyCa
                && tls_of(None, PgRoots::Public)? == PgTls::Prefer;
            match tls_of(postgres_tls, roots)? {
                PgTls::Off => Ok(None),
                PgTls::Encrypt => UpstreamTls::encrypt_only(url.host()).map(Some),
                PgTls::Verify => UpstreamTls::new(url.host(), ca_pem)
                    .map(|tls| Some(if by_ca { tls.required_by(CA_NEEDS_TLS) } else { tls })),
                // A host that TLS cannot name still works in plaintext.
                PgTls::Prefer => {
                    Ok(UpstreamTls::encrypt_only(url.host()).ok().map(UpstreamTls::optional))
                }
            }
        } else {
            tls(protocol, &url, ca_pem)
        };
        let tls = tls.context("TLS to the server")?.map(Arc::new);
        Ok(Mode::Record { upstream: url.upstream(), tls })
    });
    mode.map_err(|err| warn_unrecorded(name, &err)).ok()
}

/// One `UpstreamTls` per upstream host, so the server name matches the URL.
fn tls(
    protocol: Protocol,
    url: &DepUrl,
    ca_pem: Option<&[u8]>,
) -> Result<Option<UpstreamTls>, ProxyError> {
    if !url.wants_tls() {
        return Ok(None);
    }
    // The app itself would skip the check, so the proxy skips it too.
    Ok(Some(match (url.trusts_server_certificate(), protocol) {
        (false, _) => UpstreamTls::new(url.host(), ca_pem)?,
        (true, Protocol::Mssql) => UpstreamTls::trust_any(url.host())?,
        (true, _) => UpstreamTls::encrypt_only(url.host())?,
    }))
}

/// The CA file that the app itself names: `sslrootcert` in the URL, else `PGSSLROOTCERT`. As in
/// libpq, `sslmode=require` with such a file checks the certificate.
fn root_cert(path: Option<String>) -> Option<Vec<u8>> {
    // `system` means the system roots, which are always trusted.
    let path = path.filter(|path| !path.is_empty() && path != "system")?;
    let pem = std::fs::read(&path);
    pem.map_err(|err| eprintln!("reproit: cannot read sslrootcert {path:?}: {err}")).ok()
}

/// TLS from the proxy to the real Postgres server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgTls {
    Off,
    /// TLS when the server offers it, without a check of the certificate. Else plaintext.
    Prefer,
    /// TLS, without a check of the certificate.
    Encrypt,
    /// TLS, and the certificate must match the host and a trusted CA.
    Verify,
}

/// What the certificate of the Postgres server is checked against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgRoots {
    /// No CA is named.
    Public,
    /// The app names a CA file, which, as in libpq, checks the certificate under `require`.
    AppFile,
    /// `[proxy] upstream_ca`. It turns the check on, also with no TLS mode.
    ProxyCa,
    /// `sslrootcert=system`, which libpq treats as `verify-full`.
    System,
}

const SSL_MODES: [&str; 7] =
    ["disable", "allow", "prefer", "require", "no-verify", "verify-ca", "verify-full"];

/// Postgres TLS as libpq does it. The mode is `[proxy] postgres_tls`, else the URL, else
/// `PGSSLMODE`, else `prefer`. `require` encrypts and does not check the certificate, because
/// managed servers (RDS, Heroku) use a CA that no system trusts. `verify-ca`, `verify-full`,
/// the Prisma `sslaccept=strict`, `sslrootcert=system`, `[proxy] upstream_ca`, and a CA file of
/// the app check it. `sslmode=disable` stays off unless `[proxy] postgres_tls` says otherwise.
///
/// # Errors
/// `sslmode`, `ssl`, or `PGSSLMODE` is not a known mode. A typo must not become a weaker mode.
pub fn postgres_tls_of(
    url: &DepUrl,
    set: Option<PostgresTls>,
    pgsslmode: Option<&str>,
    roots: PgRoots,
) -> Result<PgTls> {
    let sslmode = url.option("sslmode");
    let ssl = url.option("ssl");
    let env = pgsslmode.filter(|_| sslmode.is_none() && ssl.is_none());
    for (name, mode) in
        [("sslmode", sslmode.as_deref()), ("ssl", ssl.as_deref()), ("PGSSLMODE", env)]
    {
        let flags: &[&str] = if name == "ssl" { &["true", "false", "1", "0"] } else { &[] };
        let known = mode.is_none_or(|m| {
            m.is_empty() || SSL_MODES.iter().chain(flags).any(|known| m.eq_ignore_ascii_case(known))
        });
        // The value is not shown: a mistyped URL can put a password in it.
        ensure!(known, "unknown {name}. Use one of: {}", SSL_MODES.join(", "));
    }
    let mode = sslmode.or(ssl);
    let mode = mode.as_deref().or(env).unwrap_or_default().to_ascii_lowercase();
    // Drivers that take `ssl=true` check the certificate.
    let strict =
        matches!(&*mode, "verify-ca" | "verify-full" | "true" | "1") || roots == PgRoots::System;
    let set = set.unwrap_or(match &*mode {
        "disable" | "false" | "0" => PostgresTls::Off,
        "require" | "no-verify" => PostgresTls::Require,
        _ if strict || roots == PgRoots::ProxyCa => PostgresTls::Require,
        _ => PostgresTls::Prefer,
    });
    let verify =
        strict || roots != PgRoots::Public || url.option("sslaccept").as_deref() == Some("strict");
    Ok(match set {
        PostgresTls::Off => PgTls::Off,
        PostgresTls::Prefer => PgTls::Prefer,
        PostgresTls::Require if verify => PgTls::Verify,
        PostgresTls::Require => PgTls::Encrypt,
    })
}
