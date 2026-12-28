//! TLS settings that sit next to a host and port pair. The proxy takes them for its connection
//! to the real server. The app gets them turned off, because the certificate that it would
//! check names the real server, not the proxy on loopback.

use reproit_record::Protocol;
use url::form_urlencoded::byte_serialize;

use super::{Lookup, Pair};

/// n8n has its own TLS variables, after its `DB_POSTGRESDB_` prefix.
const N8N: &str = "DB_POSTGRESDB_HOST";
const N8N_PREFIX: &str = "DB_POSTGRESDB_SSL_";

fn prefix(pair: &Pair) -> &str {
    pair.host_var.strip_suffix("HOST").unwrap_or(&pair.host_var)
}

fn set(get: Lookup, name: &str) -> Option<String> {
    get(name).filter(|value| !value.is_empty())
}

fn on(value: Option<String>) -> bool {
    value.is_some_and(|v| ["true", "1", "yes", "on"].contains(&&*v.to_ascii_lowercase()))
}

/// The n8n settings that turn TLS on, and whether it checks the certificate.
fn n8n(get: Lookup) -> Option<bool> {
    let var = |end: &str| set(get, &format!("{N8N_PREFIX}{end}"));
    let unchecked = var("REJECT_UNAUTHORIZED").is_some_and(|v| v.eq_ignore_ascii_case("false"));
    let files = ["CA", "CERT", "KEY"].iter().any(|end| var(end).is_some());
    (on(var("ENABLED")) || files || unchecked).then_some(!unchecked)
}

/// The scheme and query of the URL that stands for `pair`.
///
/// # Errors
/// The app sends a client certificate, which the proxy cannot do.
pub(super) fn upstream(
    pair: &Pair,
    protocol: Protocol,
    get: Lookup,
) -> Result<(&'static str, String), &'static str> {
    let var = |end: &str| set(get, &format!("{}{end}", prefix(pair)));
    let encode = |text: String| byte_serialize(text.as_bytes()).collect::<String>();
    let mut query = Vec::new();
    let scheme = match protocol {
        Protocol::Redis if on(var("TLS")) || on(var("SSL")) => "rediss",
        Protocol::Redis => "redis",
        Protocol::Mysql => {
            if let Some(mode) = var("SSLMODE").or_else(|| var("SSL_MODE")) {
                query.push(format!("ssl-mode={}", encode(mode)));
            }
            "mysql"
        }
        _ if pair.host_var == N8N => {
            if ["CERT", "KEY"].iter().any(|end| set(get, &format!("{N8N_PREFIX}{end}")).is_some()) {
                return Err("the proxy cannot send the client certificate of the app");
            }
            if let Some(checked) = n8n(get) {
                let mode = if checked { "verify-full" } else { "require" };
                query.push(format!("sslmode={mode}"));
            }
            "postgresql"
        }
        _ => {
            if let Some(mode) = var("SSLMODE") {
                query.push(format!("sslmode={}", encode(mode)));
            }
            if let Some(path) = var("SSLROOTCERT") {
                query.push(format!("sslrootcert={}", encode(path)));
            }
            "postgresql"
        }
    };
    let mark = if query.is_empty() { "" } else { "?" };
    Ok((scheme, format!("{mark}{}", query.join("&"))))
}

/// The TLS variables that the app must get, only for those that it has.
pub(super) fn app_vars(pair: &Pair, get: Lookup) -> Vec<(String, String)> {
    let name = |end: &str| format!("{}{end}", prefix(pair));
    let has = |end: &str| set(get, &name(end)).is_some();
    let mut vars = Vec::new();
    match pair.protocol {
        Some(Protocol::Redis) => {
            let tls = ["TLS", "SSL"].iter().filter(|end| on(set(get, &name(end))));
            vars.extend(tls.map(|end| (name(end), "false".to_owned())));
        }
        Some(Protocol::Mysql) => {
            let modes = ["SSLMODE", "SSL_MODE"].iter().filter(|end| has(end));
            vars.extend(modes.map(|end| (name(end), "DISABLED".to_owned())));
        }
        _ if pair.host_var == N8N => {
            if n8n(get).is_some() {
                let off = [("ENABLED", "false"), ("CA", ""), ("CERT", ""), ("KEY", "")];
                let off = off.into_iter().chain([("REJECT_UNAUTHORIZED", "true")]);
                vars.extend(off.map(|(end, v)| (format!("{N8N_PREFIX}{end}"), v.to_owned())));
            }
        }
        // `postgres_env` settles `PGSSLMODE`. That keeps TLS for a second database of the app.
        _ if pair.host_var == "PGHOST" && !has("SSLROOTCERT") => {}
        // libpq checks the certificate under `prefer` too when a root file is named.
        _ if has("SSLMODE") || has("SSLROOTCERT") => {
            vars.push((name("SSLMODE"), "disable".to_owned()));
        }
        _ => {}
    }
    vars
}
