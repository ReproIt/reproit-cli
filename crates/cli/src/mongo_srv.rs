//! The proxy relays to one host, so record mode turns a `mongodb+srv://` URL or a host list into
//! a plain `mongodb://` URL of the primary. The `+srv` rules are those of the MongoDB "Initial
//! DNS Seedlist Discovery" specification. No error holds the URL, the login, or the query.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use hickory_resolver::TokioResolver;
use hickory_resolver::proto::rr::RData;
use reproit_proxy::{UpstreamTls, mongo_primary};

use crate::urls::DepUrl;

const MAX_HOSTS: usize = 50;
const DNS_TIMEOUT: Duration = Duration::from_secs(10);

/// The URL split around its host part. All parts are as they were.
struct Parts<'a> {
    srv: bool,
    /// The user info with its `@`, or nothing.
    user: &'a str,
    hosts: &'a str,
    path: &'a str,
    query: &'a str,
    fragment: &'a str,
}

fn split(url: &str) -> Result<Parts<'_>> {
    let (scheme, rest) = url.split_once("://").context("the MongoDB URL has no scheme://")?;
    ensure!(matches!(scheme, "mongodb" | "mongodb+srv"), "not a MongoDB URL");
    let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    // A raw `/`, `?`, or `#` in a password would make a part of it look like the host.
    ensure!(!tail.contains('@'), "percent-encode `@`, `/`, `?`, and `#` in the MongoDB URL");
    let (user, hosts) = authority.split_at(authority.rfind('@').map_or(0, |at| at + 1));
    let (tail, fragment) = tail.split_at(tail.find('#').unwrap_or(tail.len()));
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    Ok(Parts { srv: scheme == "mongodb+srv", user, hosts, path, query, fragment })
}

/// True for a URL that [`pin`] must turn into a URL with one host.
#[must_use]
pub fn needs_pin(url: &str) -> bool {
    split(url).is_ok_and(|parts| parts.srv || parts.hosts.contains(','))
}

/// The resolver of the system configuration.
///
/// # Errors
/// The system DNS configuration cannot be read.
pub fn system_dns() -> Result<TokioResolver> {
    let builder = TokioResolver::builder_tokio().context("read the DNS configuration")?;
    builder.build().context("start the DNS resolver")
}

/// Turns `url` into the equivalent `mongodb://` URL of one host: the primary, or with
/// `loadBalanced=true` the first host. `ca_pem` holds more trusted CAs for the TLS probes.
///
/// # Errors
/// The URL or its DNS records break a rule of the specification, DNS takes over 10 s, or no
/// host answers as the primary.
pub async fn pin(url: &str, dns: &TokioResolver, ca_pem: Option<&[u8]>) -> Result<String> {
    let parts = split(url)?;
    let pairs = parts.query.split('&').filter(|pair| !pair.is_empty());
    let mut options: Vec<String> = pairs.map(str::to_owned).collect();
    let (mut seeds, domain) = if parts.srv {
        // Without this check the error below could show a part of a mistyped password.
        let name = parts.hosts.trim_end_matches('.');
        ensure!(is_name(name), "mongodb+srv:// takes one host name with no port");
        let service = value(&options, "srvServiceName").unwrap_or("mongodb");
        ensure!(is_name(service), "srvServiceName is not a service name");
        let query = format!("_{service}._tcp.{name}.");
        let records = tokio::time::timeout(DNS_TIMEOUT, discover(dns, &query, name));
        let (seeds, txt) = records.await.map_err(|_| anyhow!("DNS for {name} timed out"))??;
        for pair in txt {
            if value(&options, key(&pair)).is_none() {
                options.push(pair);
            }
        }
        (seeds, Some(name))
    } else {
        let seeds: Result<Vec<DepUrl>> = parts.hosts.split(',').map(seed).collect();
        (seeds?, None)
    };
    ensure!((1..=MAX_HOSTS).contains(&seeds.len()), "give 1 to {MAX_HOSTS} MongoDB hosts");
    let tls = tls_option(&mut options, parts.srv)?;
    let load_balanced =
        value(&options, "loadBalanced").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    options.retain(|pair| {
        !["srvMaxHosts", "srvServiceName"].iter().any(|name| key(pair).eq_ignore_ascii_case(name))
    });
    let host = if load_balanced {
        seeds.swap_remove(0)
    } else {
        find_primary(seeds, tls, ca_pem, domain).await?
    };
    let path = if parts.path.is_empty() && !options.is_empty() { "/" } else { parts.path };
    let mark = if options.is_empty() { "" } else { "?" };
    let (user, addr, query) = (parts.user, host.upstream(), options.join("&"));
    Ok(format!("mongodb://{user}{addr}{path}{mark}{query}{}", parts.fragment))
}

/// The hosts of the SRV records at `query`, and the options of the TXT record at `name`.
async fn discover(
    dns: &TokioResolver,
    query: &str,
    name: &str,
) -> Result<(Vec<DepUrl>, Vec<String>)> {
    let txt_query = format!("{name}.");
    let (srv, txt) = tokio::join!(dns.srv_lookup(query), dns.txt_lookup(txt_query.as_str()));
    let srv = srv.with_context(|| format!("no SRV records for {name}"))?;
    let mut seeds = Vec::new();
    for record in srv.answers() {
        let RData::SRV(srv) = &record.data else { continue };
        let target = srv.target.to_ascii();
        let target = target.trim_end_matches('.');
        ensure!(
            in_domain(target, name),
            "an SRV record of {name} names {target}, which is outside its domain"
        );
        seeds.push(seed(&format!("{target}:{}", srv.port))?);
    }
    let txt = match txt {
        Ok(lookup) => lookup,
        Err(err) if err.is_no_records_found() => return Ok((seeds, Vec::new())),
        Err(err) => return Err(err).with_context(|| format!("TXT lookup for {name}")),
    };
    let records: Vec<_> = txt
        .answers()
        .iter()
        .filter_map(|record| match &record.data {
            RData::TXT(txt) => Some(txt.txt_data.concat()),
            _ => None,
        })
        .collect();
    ensure!(records.len() <= 1, "{name} has more than one TXT record");
    Ok((seeds, txt_options(&records.concat(), name)?))
}

/// The options of the TXT record of `name`: only those that the specification allows.
fn txt_options(record: &[u8], name: &str) -> Result<Vec<String>> {
    let joined = std::str::from_utf8(record);
    let joined = joined.with_context(|| format!("the TXT record of {name} is not text"))?;
    let mut options = Vec::new();
    for pair in joined.split('&').filter(|pair| !pair.is_empty()) {
        let allowed = ["authSource", "replicaSet", "loadBalanced"];
        let plain = |v: &str| v.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.$%".contains(&b));
        ensure!(
            pair.split_once('=').is_some_and(|(k, v)| {
                allowed.iter().any(|a| k.eq_ignore_ascii_case(a)) && !v.is_empty() && plain(v)
            }),
            "the TXT record of {name} holds an option that is not allowed"
        );
        options.push(pair.to_owned());
    }
    Ok(options)
}

/// Takes the `tls` and `ssl` options out and puts back one `tls` in the spelling that
/// [`DepUrl::wants_tls`] reads. `+srv` has TLS on unless the URL says no.
fn tls_option(options: &mut Vec<String>, srv: bool) -> Result<bool> {
    let mut said = None;
    for name in ["tls", "ssl"] {
        let Some(text) = value(options, name) else { continue };
        let on = text.eq_ignore_ascii_case("true");
        ensure!(on || text.eq_ignore_ascii_case("false"), "{name} must be true or false");
        ensure!(said.is_none_or(|said| said == on), "tls and ssl disagree");
        said = Some(on);
    }
    options.retain(|pair| !["tls", "ssl"].iter().any(|n| key(pair).eq_ignore_ascii_case(n)));
    let tls = said.unwrap_or(srv);
    if srv || said.is_some() {
        options.push(format!("tls={tls}"));
    }
    Ok(tls)
}

/// The first seed that is the primary, or else the host that a seed names as the primary. For
/// `+srv` the named host must be in `domain`.
async fn find_primary(
    seeds: Vec<DepUrl>,
    tls: bool,
    ca_pem: Option<&[u8]>,
    domain: Option<&str>,
) -> Result<DepUrl> {
    let probe = |host: DepUrl, is_seed: bool| async move {
        let role = async {
            let tls = tls.then(|| UpstreamTls::new(host.host(), ca_pem)).transpose()?;
            mongo_primary(&host.upstream(), tls.as_ref()).await
        }
        .await;
        (host, is_seed, role)
    };
    let mut seen: Vec<String> = seeds.iter().map(DepUrl::upstream).collect();
    let mut pending: FuturesUnordered<_> = seeds.into_iter().map(|h| probe(h, true)).collect();
    let mut last = String::new();
    while let Some((host, is_seed, role)) = pending.next().await {
        let addr = host.upstream();
        match role {
            Ok(role) if role.writable => return Ok(host),
            Ok(role) => {
                last = format!("{addr} is not the primary");
                // Only a seed may add a host, so a chain of hosts cannot go on forever.
                let named = role.primary.filter(|_| is_seed).and_then(|name| seed(&name).ok());
                let named = named.filter(|n| domain.is_none_or(|d| in_domain(n.host(), d)));
                if let Some(named) = named.filter(|n| !seen.contains(&n.upstream())) {
                    seen.push(named.upstream());
                    pending.push(probe(named, false));
                }
            }
            Err(err) => last = format!("{addr}: {err}"),
        }
    }
    bail!("no MongoDB host answered as the primary ({last})")
}

/// One `host[:port]` of a list, an SRV record, or a `hello` reply.
fn seed(hostport: &str) -> Result<DepUrl> {
    // The parser's own error shows its input, which may be a part of a mistyped password.
    DepUrl::parse(&format!("mongodb://{hostport}"))
        .ok()
        .filter(|url| url.host().bytes().all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b)))
        .context("a MongoDB host is not host:port")
}

fn is_name(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

/// The specification's parent domain rule. A queried name of 1 or 2 labels is its own parent.
fn in_domain(target: &str, queried: &str) -> bool {
    let parent = match queried.split_once('.') {
        Some((_, parent)) if parent.contains('.') => parent,
        _ => queried,
    };
    target.to_ascii_lowercase().ends_with(&format!(".{}", parent.to_ascii_lowercase()))
}

fn key(pair: &str) -> &str {
    pair.split_once('=').map_or(pair, |(key, _)| key)
}

/// The value of the last option `name`, in any case.
fn value<'a>(options: &'a [String], name: &str) -> Option<&'a str> {
    let mut found = options.iter().rev().filter_map(|pair| pair.split_once('='));
    found.find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value)
}
