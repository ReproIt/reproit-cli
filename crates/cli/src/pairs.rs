//! Apps that name a server with a host variable and a port variable, and not with a URL. The
//! table in docs/protocol.md lists the names, and `[env]` takes others as `HOST:PORT`. No
//! message here holds a value of a variable, because a host name can be private.

mod env;
mod tls;

pub use env::{Recording, Replayed, Source, record, replay};

use std::net::SocketAddr;

use reproit_record::Protocol;

use crate::config::EnvNames;
use crate::urls::parse_dep;

/// Reads a variable of the app: from the shell, and in replay also from `.env` files.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Put before the protocol in a `Capture::backend_env` shape. So a pair is never read as a URL.
const SHAPE: &str = "pair+";
/// `Capture::backend_env` holds this name, which no variable has, when the CLI that recorded it
/// knows pairs. With it, a pair that is not there was not set at record time.
pub const MARKER: &str = "reproit:pairs";
/// `Capture` keeps at most 32 variables. The URL and queue variables take 24, the marker one.
pub const MAX_KEPT: usize = 7;

/// How the protocol of a pair is known.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Fixed(Protocol),
    /// `PAPERLESS_DBENGINE`, with `PostgreSQL` when it is not set, as Paperless-ngx does it.
    Paperless,
    /// `DB_HOST` and `DATABASE_HOST` name no server type.
    Generic,
}

const TABLE: [(&str, &str, Kind); 8] = [
    ("PGHOST", "PGPORT", Kind::Fixed(Protocol::Postgres)),
    ("POSTGRES_HOST", "POSTGRES_PORT", Kind::Fixed(Protocol::Postgres)),
    // n8n.
    ("DB_POSTGRESDB_HOST", "DB_POSTGRESDB_PORT", Kind::Fixed(Protocol::Postgres)),
    ("PAPERLESS_DBHOST", "PAPERLESS_DBPORT", Kind::Paperless),
    ("DB_HOST", "DB_PORT", Kind::Generic),
    ("DATABASE_HOST", "DATABASE_PORT", Kind::Generic),
    ("MYSQL_HOST", "MYSQL_PORT", Kind::Fixed(Protocol::Mysql)),
    ("REDIS_HOST", "REDIS_PORT", Kind::Fixed(Protocol::Redis)),
];

/// The variables that say which database a generic pair is for, after its `DB_` or `DATABASE_`.
const TYPES: [&str; 7] = ["CONNECTION", "TYPE", "CLIENT", "ENGINE", "DRIVER", "DIALECT", "ADAPTER"];

/// The server that a pair names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Server {
    At {
        host: String,
        port: u16,
    },
    /// The proxy cannot reach it. The text says why, with no value.
    Unusable(&'static str),
}

/// A pair whose host variable is set.
#[derive(Clone, Debug)]
pub struct Pair {
    pub host_var: String,
    pub port_var: String,
    /// `[env]` names this pair, so it wins over a URL variable.
    pub configured: bool,
    /// `None` when nothing says which server type it is.
    pub protocol: Option<Protocol>,
    pub server: Server,
    /// The host variable holds `host:port`, so the app gets that form too.
    combined: bool,
}

/// The names of every pair: those of `[env]` first, then the table.
fn names(env: &EnvNames) -> impl Iterator<Item = (&str, &str, bool, Kind)> {
    let configured =
        env.pairs.iter().map(|p| (p.host.as_str(), p.port.as_str(), true, Kind::Fixed(p.protocol)));
    let known = TABLE.iter().filter(|(host, ..)| !env.pairs.iter().any(|p| p.host == *host));
    configured.chain(known.map(|&(host, port, kind)| (host, port, false, kind)))
}

/// The pairs whose host variable has a value.
#[must_use]
pub fn find(env: &EnvNames, get: Lookup) -> Vec<Pair> {
    let set = |name: &str| get(name).filter(|value| !value.is_empty());
    let pair = |(host_var, port_var, configured, kind): (&str, &str, bool, Kind)| {
        // libpq connects to `PGHOSTADDR` and uses `PGHOST` only as the name in the certificate.
        let addr = set("PGHOSTADDR").filter(|_| host_var == "PGHOST");
        let host = addr.or_else(|| set(host_var))?;
        let port = set(port_var);
        let (server, embedded) = read_server(&host, port.as_deref());
        let protocol = match kind {
            Kind::Fixed(protocol) => Some(protocol),
            Kind::Paperless => match set("PAPERLESS_DBENGINE").as_deref().map(str::trim) {
                Some("sqlite") => return None,
                Some("mariadb") => Some(Protocol::Mysql),
                _ => Some(Protocol::Postgres),
            },
            Kind::Generic => {
                let prefix = host_var.strip_suffix("HOST").unwrap_or(host_var);
                let port = embedded.or_else(|| port.as_deref()?.trim().parse().ok());
                generic_protocol(env, &set, prefix, (&server, port))
            }
        };
        // A host with no port has the default port of its server type.
        let server = match (server, protocol) {
            (Server::At { host, port: 0 }, Some(protocol)) => {
                Server::At { host, port: default_port(protocol) }
            }
            (server, _) => server,
        };
        let (host_var, port_var) = (host_var.to_owned(), port_var.to_owned());
        let combined = embedded.is_some();
        Some(Pair { host_var, port_var, configured, protocol, server, combined })
    };
    names(env).filter_map(pair).collect()
}

/// The server in the values of a pair, with port 0 for "not set", and the port that the host
/// value itself holds.
fn read_server(host: &str, port: Option<&str>) -> (Server, Option<u16>) {
    let unusable = |why| (Server::Unusable(why), None);
    let host = host.trim();
    if host.starts_with(['/', '@']) {
        return unusable("it names a Unix socket, not a TCP host");
    }
    if host.contains("://") || host.contains([',', '$']) || host.contains(char::is_whitespace) {
        return unusable("its value is not one host name");
    }
    let (name, own) = if let Some(inner) = host.strip_prefix('[') {
        match inner.split_once(']') {
            Some((name, "")) => (name, None),
            Some((name, rest)) if rest.starts_with(':') => (name, Some(&rest[1..])),
            _ => return unusable("its value is not one host name"),
        }
    } else {
        // More than one colon is an IPv6 address with no port.
        match host.split_once(':') {
            Some((name, rest)) if !rest.contains(':') => (name, Some(rest)),
            _ => (host, None),
        }
    };
    let number = |text: &str| text.trim().parse::<u16>().ok().filter(|port| *port != 0);
    let (own_port, port_port) = (own.map(number), port.map(number));
    if name.is_empty() || own_port == Some(None) || port_port == Some(None) {
        return unusable("its host or port is not valid");
    }
    let (own_port, port_port) = (own_port.flatten(), port_port.flatten());
    if own_port.zip(port_port).is_some_and(|(a, b)| a != b) {
        return (Server::Unusable("its host and port variables name different ports"), own_port);
    }
    let port = own_port.or(port_port).unwrap_or(0);
    (Server::At { host: name.to_owned(), port }, own_port)
}

/// The type of a `DB_` or `DATABASE_` pair: what a type variable says, else a standard port,
/// else the URL variable that names the same server. `None` when this does not give one answer.
fn generic_protocol(
    env: &EnvNames,
    set: Lookup,
    prefix: &str,
    (server, port): (&Server, Option<u16>),
) -> Option<Protocol> {
    let named: Vec<Named> = TYPES
        .iter()
        .filter_map(|end| set(&format!("{prefix}{end}")))
        .filter_map(|value| named_type(&value.to_ascii_lowercase()))
        .collect();
    if let Some(&first) = named.first() {
        let agreed = named.iter().all(|other| *other == first);
        return match first {
            Named::Pair(protocol) if agreed => Some(protocol),
            _ => None,
        };
    }
    match port {
        Some(5432) => return Some(Protocol::Postgres),
        Some(3306) => return Some(Protocol::Mysql),
        _ => {}
    }
    let urls = [(&env.database, Protocol::Postgres), (&env.mysql, Protocol::Mysql)];
    let same = |(name, protocol): &(&String, Protocol)| {
        let url = set(name).and_then(|value| parse_dep(*protocol, &value).ok());
        let Server::At { host, port } = server else { return false };
        url.is_some_and(|url| {
            let port = if *port == 0 { default_port(*protocol) } else { *port };
            same_server((url.host(), url.port()), (host, port))
        })
    };
    let mut matches = urls.iter().filter(|url| same(url));
    matches.next().filter(|_| matches.next().is_none()).map(|(_, protocol)| *protocol)
}

/// The database that a type variable names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Named {
    Pair(Protocol),
    /// One that a pair cannot use.
    Other,
}

/// `None` for a value that names no database.
fn named_type(value: &str) -> Option<Named> {
    let has = |parts: &[&str]| parts.iter().any(|part| value.contains(part));
    if has(&["postgres", "pgsql", "psql", "psycopg", "asyncpg"]) || value == "pg" {
        Some(Named::Pair(Protocol::Postgres))
    } else if has(&["mysql", "mariadb"]) {
        Some(Named::Pair(Protocol::Mysql))
    } else if has(&["sqlite", "sqlsrv", "mssql", "sqlserver", "oracle", "mongo"]) {
        Some(Named::Other)
    } else {
        None
    }
}

fn default_port(protocol: Protocol) -> u16 {
    match protocol {
        Protocol::Mysql => 3306,
        Protocol::Redis => 6379,
        _ => 5432,
    }
}

/// True when two addresses are one server. The loopback names count as one.
#[must_use]
pub fn same_server(a: (&str, u16), b: (&str, u16)) -> bool {
    let host = |name: &str| {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        let local = ["localhost", "127.0.0.1", "::1"].contains(&&*name);
        if local { "localhost".to_owned() } else { name }
    };
    a.1 == b.1 && host(a.0) == host(b.0)
}

impl Pair {
    /// The variables that point the app at the proxy at `addr`.
    #[must_use]
    pub fn app_vars(&self, addr: SocketAddr, get: Lookup) -> Vec<(String, String)> {
        let host = if self.combined { addr.to_string() } else { addr.ip().to_string() };
        let mut vars =
            vec![(self.host_var.clone(), host), (self.port_var.clone(), addr.port().to_string())];
        if self.host_var == "PGHOST" && get("PGHOSTADDR").is_some_and(|v| !v.is_empty()) {
            vars.push(("PGHOSTADDR".to_owned(), addr.ip().to_string()));
        }
        vars.extend(tls::app_vars(self, get));
        vars
    }

    /// The URL with the upstream address and TLS settings of this pair, so that the rules for
    /// URL variables apply to it. `None` when the proxy cannot reach the server.
    ///
    /// # Errors
    /// The pair asks for TLS that the proxy cannot do.
    pub fn url(&self, get: Lookup) -> Result<Option<String>, &'static str> {
        let (Server::At { host, port }, Some(protocol)) = (&self.server, self.protocol) else {
            return Ok(None);
        };
        // With `PGHOSTADDR`, the certificate has the name in `PGHOST`.
        let name = get(&self.host_var).filter(|name| {
            self.host_var == "PGHOST"
                && get("PGHOSTADDR").is_some()
                && !name.is_empty()
                && !name.starts_with(['/', '@'])
                && !name.contains(',')
        });
        let host = name.as_deref().unwrap_or(host);
        let host = if host.contains(':') { format!("[{host}]") } else { host.to_owned() };
        let (scheme, query) = tls::upstream(self, protocol, get)?;
        Ok(Some(format!("{scheme}://{host}:{port}{query}")))
    }

    /// The address to connect to, which `PGHOSTADDR` can set apart from the certificate name.
    #[must_use]
    pub fn upstream(&self) -> Option<String> {
        let Server::At { host, port } = &self.server else { return None };
        let host = if host.contains(':') { format!("[{host}]") } else { host.clone() };
        Some(format!("{host}:{port}"))
    }

    /// The `Capture::backend_env` entry: both names and the server type, never a value.
    #[must_use]
    pub fn shape(&self) -> (String, String) {
        let protocol = match self.protocol {
            Some(Protocol::Postgres) => "postgres",
            Some(Protocol::Mysql) => "mysql",
            Some(Protocol::Redis) => "redis",
            _ => "unknown",
        };
        (self.host_var.clone(), format!("{SHAPE}{protocol}:///{}", self.port_var))
    }

    /// A pair of a capture that no variable of this machine names, so that a replay in a clean
    /// shell has it too. The capture names both variables, so `[env]` can change.
    #[must_use]
    pub fn recorded(env: &EnvNames, host_var: &str, shape: &str) -> Option<Self> {
        let (protocol, port_var) = read_shape(shape)?;
        let configured = env.pairs.iter().any(|pair| pair.host == host_var);
        let server = Server::Unusable("only the capture names it");
        let (host_var, port_var) = (host_var.to_owned(), port_var.to_owned());
        Some(Self { host_var, port_var, configured, protocol, server, combined: false })
    }

    /// The message for a pair whose server type is not clear.
    #[must_use]
    pub fn unclear(&self) -> String {
        let pair = format!("{}:{}", self.host_var, self.port_var);
        format!(
            "reproit: ${} and ${} do not say which database they name. In .reproit/config.toml, \
             set [env] database = \"{pair}\" for Postgres, or [env] mysql = \"{pair}\" for MySQL",
            self.host_var, self.port_var
        )
    }
}

/// The server type and the port variable in a `backend_env` shape of a pair: `None` for a shape
/// of another kind.
#[must_use]
pub fn read_shape(shape: &str) -> Option<(Option<Protocol>, &str)> {
    let (protocol, port_var) = shape.strip_prefix(SHAPE)?.split_once(":///")?;
    let protocol = match protocol {
        "postgres" => Some(Protocol::Postgres),
        "mysql" => Some(Protocol::Mysql),
        "redis" => Some(Protocol::Redis),
        _ => None,
    };
    let named = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let valid = !port_var.is_empty() && port_var.chars().all(named);
    valid.then_some((protocol, port_var))
}
