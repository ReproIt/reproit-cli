//! Database, cache, and broker URLs. Record mode reads the upstream address from them, and both
//! modes give the app the same URL with only the host and port changed, so the user, password,
//! database, and query reach the real server unchanged. When the proxy opens TLS to the real
//! server, the app URL also asks for plaintext to the proxy. Kafka takes a bare `host:port`.

use std::net::SocketAddr;

use anyhow::{Context, Result, bail, ensure};
use reproit_record::{Capture, Protocol};

use crate::ado::{self, Ado};

/// Reads the value of a backend variable: a URL, or for Kafka a bootstrap `host:port`, or for
/// SQL Server also an ADO.NET connection string or a `jdbc:sqlserver://` URL.
///
/// # Errors
/// As [`DepUrl::parse`]. A Kafka value with a list of brokers is refused, because the proxy
/// relays to one broker.
pub fn parse_dep(protocol: Protocol, value: &str) -> Result<DepUrl> {
    if protocol == Protocol::Mssql && (ado::is_jdbc(value) || !value.contains("://")) {
        let (ado, host, port) = Ado::parse(value).context("SQL Server connection string")?;
        let (head, tail) = (String::new(), String::new());
        return Ok(DepUrl { head, host, port, tail, ado: Some(ado) });
    }
    if protocol != Protocol::Kafka || value.contains("://") {
        return DepUrl::parse(value);
    }
    ensure!(!value.contains(','), "give one Kafka broker host:port, not a list");
    let mut url = DepUrl::parse(&format!("kafka://{value}"))?;
    url.head = String::new();
    Ok(url)
}

/// A URL split around its host and port.
#[derive(Debug, PartialEq, Eq)]
pub struct DepUrl {
    /// `scheme://` and the user info with its `@`, if any.
    head: String,
    host: String,
    port: u16,
    /// The path, query, and fragment, as they were.
    tail: String,
    /// Set for an ADO.NET connection string or a `jdbc:sqlserver:` URL. Then only this field
    /// is used.
    ado: Option<Ado>,
}

impl DepUrl {
    /// # Errors
    /// The URL has no `scheme://`, no TCP host, a bad port, or an unknown scheme with no port.
    /// No error holds the URL, because record mode prints them and a URL holds a password.
    pub fn parse(url: &str) -> Result<Self> {
        let (scheme, rest) = url.split_once("://").context("the URL has no scheme://")?;
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(end);
        // A password may hold a raw `@`, so the host starts after the last one.
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((user, hostport)) => (Some(user), hostport),
            None => (None, authority),
        };
        if scheme.ends_with("+srv") || hostport.contains(',') {
            bail!("give one host and port (no +srv, no host list)");
        }
        let (host, port) = split_host_port(hostport)?;
        // A driver takes these before the host of the URL, so the app would pass by the proxy.
        let socket = query_pairs(tail).any(|(key, _)| SOCKET_KEYS.contains(&key));
        ensure!(
            !socket && !host.is_empty() && !host.to_ascii_lowercase().starts_with("%2f"),
            "a Unix socket or a host= option cannot go through the proxy. Use a TCP host and \
             port, for Cloud SQL those of the Cloud SQL Auth Proxy (see docs/deploying.md)"
        );
        let port = match port {
            Some(port) => port,
            None => default_port(scheme).context("no port and an unknown scheme")?,
        };
        let head = match userinfo {
            Some(user) => format!("{scheme}://{user}@"),
            None => format!("{scheme}://"),
        };
        Ok(Self { head, host: host.to_owned(), port, tail: tail.to_owned(), ado: None })
    }

    /// The upstream `host:port`, with brackets around an IPv6 host.
    #[must_use]
    pub fn upstream(&self) -> String {
        format!("{}:{}", bracket(&self.host), self.port)
    }

    /// The same URL pointed at `addr`.
    #[must_use]
    pub fn with_addr(&self, addr: SocketAddr) -> String {
        if let Some(ado) = &self.ado {
            return ado.rewrite(addr, false);
        }
        format!("{}{addr}{}", self.head, self.tail)
    }

    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The real server needs TLS: `rediss://`, `amqps://`, MongoDB `tls=true` or `ssl=true`, a Postgres
    /// `sslmode` of `require`, `verify-ca`, or `verify-full`, or a MySQL `ssl-mode` of
    /// `REQUIRED`, `VERIFY_CA`, or `VERIFY_IDENTITY` (also `sslmode=require`, `ssl=true`, a JSON
    /// `ssl={...}`, or a Prisma `sslaccept`). More Postgres modes: `upstream::postgres_tls_of`.
    #[must_use]
    pub fn wants_tls(&self) -> bool {
        if let Some(ado) = &self.ado {
            return ado.wants_tls();
        }
        match self.scheme() {
            "rediss" | "amqps" => true,
            "mongodb" => query_pairs(&self.tail).any(|(key, value)| {
                (key.eq_ignore_ascii_case("tls") || key.eq_ignore_ascii_case("ssl"))
                    && value.eq_ignore_ascii_case("true")
            }),
            "mssql" | "sqlserver" => {
                // A missing `encrypt` counts as off, and the proxy then relays plaintext.
                query_pairs(&self.tail)
                    .filter(|(key, _)| key.eq_ignore_ascii_case("encrypt"))
                    .last()
                    .is_some_and(|(_, v)| {
                        ["true", "yes", "mandatory", "strict"].contains(&&*v.to_ascii_lowercase())
                    })
            }
            "mysql" | "mariadb" if self.is_jdbc() => {
                // Connector/J needs TLS only for these. `useSSL=true` alone means "prefer".
                let pairs =
                    query_pairs(&self.tail).filter(|(k, _)| ["sslMode", "requireSSL"].contains(k));
                pairs.last().is_some_and(|(_, v)| {
                    let v = v.to_ascii_lowercase();
                    TLS_VALUES.contains(&&*v) || v == "trust"
                })
            }
            scheme => {
                let mode = query_pairs(&self.tail)
                    .filter(|(key, _)| plaintext_pair(scheme, key).is_some())
                    .last()
                    .map(|(_, value)| value.to_ascii_lowercase());
                mode.is_some_and(|m| TLS_VALUES.contains(&&*m) || m.starts_with(['{', '%']))
            }
        }
    }

    /// The URL for the app, pointed at the proxy at `addr`. The app talks plaintext to the
    /// proxy on loopback, and the proxy opens TLS to the real server itself.
    #[must_use]
    pub fn app_url(&self, addr: SocketAddr) -> String {
        if let Some(ado) = &self.ado {
            return ado.rewrite(addr, true);
        }
        if self.is_mssql_url() {
            return format!("{}{addr}{}", self.head, plain_encrypt(&self.tail));
        }
        if self.head.starts_with("mongodb://") {
            return self.mongo_url(addr);
        }
        // The Postgres proxy settles TLS with the server by itself, also for `prefer`.
        let preferred = self.is_jdbc() && query_pairs(&self.tail).any(|p| p == ("useSSL", "true"));
        if !self.wants_tls() && !self.is_postgres() && !preferred {
            return self.with_addr(addr);
        }
        let scheme = self.scheme();
        let head = match (self.head.strip_prefix("rediss://"), self.head.strip_prefix("amqps://")) {
            (Some(rest), _) => format!("redis://{rest}"),
            (_, Some(rest)) => format!("amqp://{rest}"),
            _ => self.head.clone(),
        };
        let tail = match self.tail.split_once('?') {
            Some((path, rest)) => {
                let (query, fragment) =
                    rest.split_once('#').map_or((rest, None), |(q, f)| (q, Some(f)));
                let pairs: Vec<&str> = query
                    .split('&')
                    .map(|pair| app_pair(scheme, pair))
                    .filter(|pair| !pair.is_empty())
                    .collect();
                let fragment = fragment.map(|f| format!("#{f}")).unwrap_or_default();
                let mark = if pairs.is_empty() { "" } else { "?" };
                format!("{path}{mark}{}{fragment}", pairs.join("&"))
            }
            None => self.tail.clone(),
        };
        format!("{head}{addr}{tail}")
    }

    /// The database of the scheme: `postgresql` for `postgresql+psycopg2://` and for
    /// `jdbc:postgresql://`.
    fn scheme(&self) -> &str {
        let head = self.head.strip_prefix("jdbc:").unwrap_or(&self.head);
        head.split(['+', ':']).next().unwrap_or_default()
    }

    fn is_jdbc(&self) -> bool {
        self.head.starts_with("jdbc:")
    }

    fn is_postgres(&self) -> bool {
        matches!(self.scheme(), "postgres" | "postgresql")
    }

    /// The decoded value of the query option `name`.
    #[must_use]
    pub fn option(&self, name: &str) -> Option<String> {
        let raw = query_pairs(&self.tail).filter(|(key, _)| *key == name).last()?.1;
        let mut decoded = url::form_urlencoded::parse(raw.as_bytes());
        decoded.next().map(|(value, _)| value.into_owned())
    }

    /// The SQL Server database: `Database` or `Initial Catalog`, or the first path segment of a
    /// URL. It is the only part of a SQL Server value that a shape may keep.
    #[must_use]
    pub fn mssql_database(&self) -> Option<String> {
        if let Some(ado) = &self.ado {
            return ado.database().map(str::to_owned);
        }
        let path = self.tail.split(['?', '#']).next().unwrap_or_default();
        let name = path.trim_start_matches('/').split('/').next().unwrap_or_default();
        (!name.is_empty()).then(|| name.to_owned())
    }

    /// The same value with the database set to `name`. The server stays as it was.
    #[must_use]
    pub fn with_mssql_database(&self, name: &str) -> String {
        if let Some(ado) = &self.ado {
            return ado.with_database(name);
        }
        let rest = self.tail.trim_start_matches('/');
        let after = rest.find(['/', '?', '#']).map_or("", |i| &rest[i..]);
        format!("{}{}:{}/{name}{after}", self.head, bracket(&self.host), self.port)
    }

    fn is_mssql_url(&self) -> bool {
        self.head.starts_with("mssql://") || self.head.starts_with("sqlserver://")
    }

    /// The app itself would accept any server certificate: `TrustServerCertificate=True`,
    /// `trustServerCertificate=true` in a URL, or the Prisma `sslaccept=accept_invalid_certs` for
    /// MySQL. Record mode then does not check it either.
    #[must_use]
    pub fn trusts_server_certificate(&self) -> bool {
        if let Some(ado) = &self.ado {
            return ado.trusts_server_certificate();
        }
        if self.scheme() == "mysql" {
            return query_pairs(&self.tail).any(|p| p == ("sslaccept", "accept_invalid_certs"));
        }
        let last = |name: &str| {
            let pairs = query_pairs(&self.tail).filter(|(key, _)| key.eq_ignore_ascii_case(name));
            pairs.last().map(|(_, value)| value.to_ascii_lowercase())
        };
        // Strict always checks the certificate, whatever the trust flag says.
        self.is_mssql_url()
            && matches!(last("trustservercertificate").as_deref(), Some("true" | "yes"))
            && last("encrypt").as_deref() != Some("strict")
    }

    /// MongoDB: no TLS options, no `auth*` options without a user, and `directConnection=true`,
    /// so that a driver never follows a replica set member list around the proxy. No
    /// `replicaSet`: a driver marks a server unknown when it cannot confirm the set name.
    fn mongo_url(&self, addr: SocketAddr) -> String {
        let (path, query) = self.tail.split_once('?').unwrap_or((&self.tail, ""));
        let mut pairs: Vec<&str> = query
            .split('&')
            .filter(|pair| {
                let key = pair.split('=').next().unwrap_or_default().to_ascii_lowercase();
                !(pair.is_empty()
                    || key.starts_with("tls")
                    || ["ssl", "directconnection", "replicaset"].contains(&&*key)
                    || (key.starts_with("auth") && !self.head.contains('@')))
            })
            .collect();
        pairs.push("directConnection=true");
        let path = if path.is_empty() { "/" } else { path };
        format!("{}{addr}{path}?{}", self.head, pairs.join("&"))
    }

    /// The `scheme://` and path of the URL, with no login, host, port, or query, as
    /// `Capture::backend_env` keeps it. Empty for a bare Kafka `host:port`. A path with `:` or
    /// `@` is left out.
    #[must_use]
    pub fn shape(&self) -> String {
        let (scheme, path) = match (&self.ado, self.head.split_once("://")) {
            (Some(ado), _) => {
                let scheme = if ado.is_jdbc_url() { "jdbc:sqlserver" } else { "mssql" };
                (scheme, self.mssql_database().unwrap_or_default())
            }
            (None, Some((scheme, _))) => {
                let path = self.tail.split(['?', '#']).next().unwrap_or_default();
                (scheme, path.trim_start_matches('/').to_owned())
            }
            (None, None) => return String::new(),
        };
        // A capture refuses a shape that might hold a login, so such a path is not kept.
        let path =
            if path.contains([':', '@']) || path.contains(char::is_control) { "" } else { &path };
        let shape = format!("{}:///{path}", scheme.to_ascii_lowercase());
        // A capture refuses any other scheme.
        if Capture::backend_shape(&shape).is_some() { shape } else { String::new() }
    }

    /// The URL with the scheme and path of a recorded `shape` (see [`Self::shape`]). The user,
    /// host, port, and query stay. An empty shape changes nothing. An ADO.NET connection string
    /// takes only the database.
    #[must_use]
    pub fn with_shape(mut self, shape: &str) -> Self {
        let Some((scheme, path)) = Capture::backend_shape(shape) else { return self };
        // A `;` would add keys, such as a server of the capture's choice.
        let unsafe_name = path.contains([';', '{', '}', '=']);
        if scheme == "jdbc:sqlserver" && !self.ado.as_ref().is_some_and(Ado::is_jdbc_url) {
            let database = Some(path).filter(|p| !p.is_empty() && !unsafe_name);
            let server = (self.host.as_str(), self.port);
            return match parse_dep(Protocol::Mssql, &ado::jdbc_url(server, database)) {
                Ok(url) => url,
                Err(_) => self,
            };
        }
        if self.ado.is_some() {
            let with_db = self.with_mssql_database(path);
            let skip = path.is_empty() || unsafe_name;
            return match (skip, parse_dep(Protocol::Mssql, &with_db)) {
                (false, Ok(url)) => url,
                _ => self,
            };
        }
        // A JDBC driver takes no login before the host. The app gives its own to the driver.
        let user = self.head.split_once("://").map_or("", |(_, user)| user);
        let user = if scheme.starts_with("jdbc:") { "" } else { user };
        self.head = format!("{scheme}://{user}");
        let rest = self.tail.find(['?', '#']).map_or("", |at| &self.tail[at..]);
        self.tail = if path.is_empty() { rest.to_owned() } else { format!("/{path}{rest}") };
        self
    }

    /// Replay has no MongoDB login to replay (SCRAM proofs change in every run), so a MongoDB
    /// URL loses its user (and then `mongo_url` drops its `auth*` options).
    #[must_use]
    pub fn without_mongo_login(mut self) -> Self {
        if self.head.starts_with("mongodb") {
            "mongodb://".clone_into(&mut self.head);
        }
        self
    }
}

/// Values of a MySQL or Postgres TLS option that ask for TLS.
const TLS_VALUES: &[&str] = &[
    "require",
    "verify-ca",
    "verify-full",
    "required",
    "verify_ca",
    "verify_identity",
    "true",
    "strict",
    "accept_invalid_certs",
];

/// Query options that name a Unix socket or another host.
const SOCKET_KEYS: &[&str] =
    &["host", "hostaddr", "socket", "unix_socket", "unixSocket", "socketPath"];

/// The plaintext form of a query pair with `key`, when `key` sets TLS for `scheme`. An empty one
/// means that the pair goes: drivers disagree on how to turn `ssl` off, and Prisma turns TLS on
/// for every `sslaccept`.
fn plaintext_pair(scheme: &str, key: &str) -> Option<&'static str> {
    match (scheme, key) {
        ("postgres" | "postgresql" | "mysql", "sslmode") => Some("sslmode=disable"),
        ("mysql", "ssl-mode") => Some("ssl-mode=DISABLED"),
        // Connector/J spells these so, and MariaDB takes its own word for off.
        ("mysql", "sslMode") => Some("sslMode=DISABLED"),
        ("mariadb", "sslMode") => Some("sslMode=disable"),
        ("mysql" | "mariadb", "useSSL") => Some("useSSL=false"),
        ("mysql", "ssl") => Some("ssl=false"),
        ("postgres" | "postgresql", "ssl")
        | ("mysql", "sslaccept")
        | ("mysql" | "mariadb", "requireSSL") => Some(""),
        _ => None,
    }
}

/// A query pair for the app, which talks to the proxy.
fn app_pair<'a>(scheme: &str, pair: &'a str) -> &'a str {
    match pair {
        // The two legs have two TLS sessions, or none, so nothing can bind to the server's. With
        // `prefer`, postgres.js on TLS claims that the server lacks it, and the server ends that.
        "channel_binding=require" | "channel_binding=prefer" => "channel_binding=disable",
        // libpq refuses direct TLS together with `sslmode=disable`.
        "sslnegotiation=direct" => "",
        _ => {
            let key = pair.split_once('=').map_or(pair, |(key, _)| key);
            plaintext_pair(scheme, key).unwrap_or(pair)
        }
    }
}

/// `tail` with its `encrypt` query pair set to `false`, or added. The user's key spelling stays.
fn plain_encrypt(tail: &str) -> String {
    let (rest, fragment) = tail.split_once('#').map_or((tail, ""), |(r, _)| (r, &tail[r.len()..]));
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut found = false;
    let mut pairs: Vec<String> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let key = pair.split_once('=').map_or(pair, |(key, _)| key);
            if key.eq_ignore_ascii_case("encrypt") {
                found = true;
                format!("{key}=false")
            } else {
                pair.to_owned()
            }
        })
        .collect();
    if !found {
        pairs.push("encrypt=false".to_owned());
    }
    format!("{path}?{}{fragment}", pairs.join("&"))
}

/// The `key=value` pairs of the query in `tail`, before any fragment.
fn query_pairs(tail: &str) -> impl Iterator<Item = (&str, &str)> {
    let query = tail.split_once('?').map_or("", |(_, rest)| rest);
    let query = query.split_once('#').map_or(query, |(query, _)| query);
    query.split('&').filter_map(|pair| pair.split_once('='))
}

fn bracket(host: &str) -> String {
    if host.contains(':') { format!("[{host}]") } else { host.to_owned() }
}

pub(crate) fn split_host_port(hostport: &str) -> Result<(&str, Option<u16>)> {
    let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
        let (host, after) = inner.split_once(']').context("unclosed [ in the host")?;
        match after {
            "" => (host, None),
            _ => (host, Some(after.strip_prefix(':').context("junk after ] in the host")?)),
        }
    } else {
        match hostport.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        }
    };
    let port = match port {
        None | Some("") => None,
        Some(text) => Some(
            text.parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .context("bad port. If the password has / # or ?, percent-encode it.")?,
        ),
    };
    Ok((host, port))
}

fn default_port(scheme: &str) -> Option<u16> {
    let scheme = scheme.strip_prefix("jdbc:").unwrap_or(scheme);
    match scheme.split('+').next().unwrap_or_default() {
        "postgres" | "postgresql" => Some(5432),
        "redis" | "rediss" => Some(6379),
        "mysql" | "mariadb" => Some(3306),
        "mongodb" => Some(27017),
        "nats" => Some(4222),
        "amqp" => Some(5672),
        "amqps" => Some(5671),
        "kafka" => Some(9092),
        "mssql" | "sqlserver" => Some(1433),
        _ => None,
    }
}
