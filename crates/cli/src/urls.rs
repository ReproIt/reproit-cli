//! Database and cache URLs. Record mode reads the upstream address from them, and both modes
//! give the app the same URL with only the host and port changed, so the user, password,
//! database, and query reach the real server unchanged.

use std::net::SocketAddr;

use anyhow::{Context, Result, bail};

/// A URL split around its host and port.
#[derive(Debug, PartialEq, Eq)]
pub struct DepUrl {
    /// `scheme://` and the user info with its `@`, if any.
    head: String,
    host: String,
    port: u16,
    /// The path, query, and fragment, as they were.
    tail: String,
}

impl DepUrl {
    /// # Errors
    /// The URL has no `scheme://`, no host, a bad port, or an unknown scheme with no port.
    pub fn parse(url: &str) -> Result<Self> {
        let (scheme, rest) =
            url.split_once("://").with_context(|| format!("{url:?} has no scheme://"))?;
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(end);
        // A password may hold a raw `@`, so the host starts after the last one.
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((user, hostport)) => (Some(user), hostport),
            None => (None, authority),
        };
        let (host, port) = split_host_port(hostport).with_context(|| format!("in {url:?}"))?;
        if host.is_empty() {
            bail!("{url:?} has no host (Unix sockets are not supported)");
        }
        let port = match port {
            Some(port) => port,
            None => default_port(scheme)
                .with_context(|| format!("{url:?} has no port and an unknown scheme"))?,
        };
        let head = match userinfo {
            Some(user) => format!("{scheme}://{user}@"),
            None => format!("{scheme}://"),
        };
        Ok(Self { head, host: host.to_owned(), port, tail: tail.to_owned() })
    }

    /// The upstream `host:port`, with brackets around an IPv6 host.
    #[must_use]
    pub fn upstream(&self) -> String {
        format!("{}:{}", bracket(&self.host), self.port)
    }

    /// The same URL pointed at `addr`.
    #[must_use]
    pub fn with_addr(&self, addr: SocketAddr) -> String {
        format!("{}{addr}{}", self.head, self.tail)
    }
}

fn bracket(host: &str) -> String {
    if host.contains(':') { format!("[{host}]") } else { host.to_owned() }
}

fn split_host_port(hostport: &str) -> Result<(&str, Option<u16>)> {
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
                .with_context(|| format!("bad port {text:?}"))?,
        ),
    };
    Ok((host, port))
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "postgres" | "postgresql" => Some(5432),
        "redis" | "rediss" => Some(6379),
        "mysql" => Some(3306),
        "mongodb" => Some(27017),
        _ => None,
    }
}
