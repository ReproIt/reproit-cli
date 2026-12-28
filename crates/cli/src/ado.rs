//! SQL Server ADO.NET connection strings: `Server=host,1433;Database=x;Password='a;b'`. The
//! app gets the same string with only the `Server` host and port changed and `Encrypt` off.
//! A `jdbc:sqlserver://host:port;key=value` URL holds the same values in another syntax, so it
//! is read into the same type.

use std::net::{Ipv6Addr, SocketAddr};
use std::ops::Range;

use anyhow::{Context, Result, bail, ensure};

use crate::urls::split_host_port;

const SERVER_KEYS: [&str; 5] = ["server", "datasource", "address", "addr", "networkaddress"];

const JDBC_PREFIX: &str = "jdbc:sqlserver://";
/// Properties of the JDBC driver that name another server than the URL does. The app would then
/// pass by the proxy.
const JDBC_SERVER_KEYS: [&str; 6] =
    ["server", "servername", "port", "portnumber", "instancename", "failoverpartner"];

pub(crate) fn is_jdbc(value: &str) -> bool {
    value.get(..JDBC_PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(JDBC_PREFIX))
}

/// A `jdbc:sqlserver:` URL with no login for the server `host` and `port`.
pub(crate) fn jdbc_url((host, port): (&str, u16), database: Option<&str>) -> String {
    let host = if host.contains(':') { format!("[{host}]") } else { host.to_owned() };
    let database = database.map(|d| format!(";databaseName={d}")).unwrap_or_default();
    format!("{JDBC_PREFIX}{host}:{port}{database}")
}

/// A connection string and the byte ranges of the values that the proxy rewrites.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Ado {
    raw: String,
    /// A `jdbc:sqlserver:` URL, and not an ADO.NET string.
    jdbc: bool,
    server: Range<usize>,
    /// The `tcp:` the user wrote, kept as written.
    prefix: String,
    /// The value of the last `Encrypt` pair, if any.
    encrypt: Option<Range<usize>>,
    encrypt_on: bool,
    trust: bool,
    /// The last `Database` or `Initial Catalog` value and where it is written.
    database: Option<(Range<usize>, String)>,
}

/// One `key=value` pair. `key` has no spaces and is lower case. `range` is the value as written,
/// with its quotes.
struct Pair {
    key: String,
    value: String,
    range: Range<usize>,
}

impl Ado {
    /// Returns the string with the upstream host and port.
    pub(crate) fn parse(raw: &str) -> Result<(Self, String, u16)> {
        if is_jdbc(raw) {
            return Self::parse_jdbc(raw);
        }
        let pairs = pairs(raw)?;
        let last = |keys: &[&str]| pairs.iter().rev().find(|p| keys.contains(&p.key.as_str()));
        let Some(server) = last(&SERVER_KEYS) else {
            bail!("the connection string has no Server (or Data Source) value");
        };
        let (prefix, host, port) = parse_server(&server.value, server.range.start)?;
        let server = server.range.clone();
        Ok((Self::read(raw, &pairs, (server, prefix)), host, port))
    }

    /// `jdbc:sqlserver://host[:port][;key=value]...`. A value can be braced as `{...}`.
    fn parse_jdbc(raw: &str) -> Result<(Self, String, u16)> {
        let start = JDBC_PREFIX.len();
        let end = raw[start..].find(';').map_or(raw.len(), |at| start + at);
        let authority = &raw[start..end];
        ensure!(
            !authority.is_empty() && !authority.contains(['\\', '@', '/']),
            "write the server as jdbc:sqlserver://host:port, with no instance name"
        );
        let (host, port) = split_host_port(authority)?;
        ensure!(!host.is_empty(), "the URL has no host");
        let pairs = jdbc_pairs(raw, end)?;
        ensure!(
            !pairs.iter().any(|p| JDBC_SERVER_KEYS.contains(&p.key.as_str())),
            "give the server only as jdbc:sqlserver://host:port, with no property for it"
        );
        let ado = Self::read(raw, &pairs, (start..end, String::new()));
        Ok((ado, host.to_owned(), port.unwrap_or(1433)))
    }

    /// The settings that both syntaxes share.
    fn read(raw: &str, pairs: &[Pair], (server, prefix): (Range<usize>, String)) -> Self {
        let jdbc = is_jdbc(raw);
        let last = |keys: &[&str]| pairs.iter().rev().find(|p| keys.contains(&p.key.as_str()));
        let database: &[&str] =
            if jdbc { &["databasename", "database"] } else { &["database", "initialcatalog"] };
        let flag = |pair: Option<&Pair>, on: &[&str]| {
            pair.is_some_and(|p| on.contains(&p.value.trim().to_ascii_lowercase().as_str()))
        };
        let encrypt = last(&["encrypt"]);
        Self {
            raw: raw.to_owned(),
            jdbc,
            server,
            prefix,
            encrypt: encrypt.map(|p| p.range.clone()),
            encrypt_on: flag(encrypt, &["true", "yes", "mandatory", "strict"]),
            database: last(database).map(|p| (p.range.clone(), p.value.trim().to_owned())),
            // Strict always checks the certificate, whatever the trust flag says.
            trust: flag(last(&["trustservercertificate"]), &["true", "yes"])
                && !flag(encrypt, &["strict"]),
        }
    }

    pub(crate) fn is_jdbc_url(&self) -> bool {
        self.jdbc
    }

    pub(crate) fn database(&self) -> Option<&str> {
        self.database.as_ref().map(|(_, name)| name.as_str()).filter(|n| !n.is_empty())
    }

    /// The string with the database set to `name`, appended when it has none.
    pub(crate) fn with_database(&self, name: &str) -> String {
        let mut out = self.raw.clone();
        if let Some((range, _)) = &self.database {
            out.replace_range(range.clone(), name);
        } else {
            if !out.trim_end().ends_with(';') {
                out.push(';');
            }
            out.push_str(if self.jdbc { "databaseName=" } else { "Database=" });
            out.push_str(name);
        }
        out
    }

    pub(crate) fn wants_tls(&self) -> bool {
        self.encrypt_on
    }

    pub(crate) fn trusts_server_certificate(&self) -> bool {
        self.trust
    }

    /// The string with the server at `addr`. `plaintext` also sets `Encrypt=False`, because the
    /// proxy offers no TLS to the app.
    pub(crate) fn rewrite(&self, addr: SocketAddr, plaintext: bool) -> String {
        let server = if self.jdbc {
            addr.to_string()
        } else {
            format!("{}{},{}", self.prefix, addr.ip(), addr.port())
        };
        let mut edits = vec![(self.server.clone(), server)];
        let mut append = false;
        if plaintext {
            match &self.encrypt {
                Some(range) => edits.push((range.clone(), "False".to_owned())),
                None => append = true,
            }
        }
        // Later ranges first, so that earlier offsets stay valid.
        edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        let mut out = self.raw.clone();
        for (range, text) in edits {
            out.replace_range(range, &text);
        }
        if append {
            if !out.trim_end().ends_with(';') {
                out.push(';');
            }
            out.push_str(if self.jdbc { "encrypt=false" } else { "Encrypt=False" });
        }
        out
    }
}

/// The properties of a JDBC URL from byte `at`. A `;` inside braces is part of a value.
fn jdbc_pairs(text: &str, at: usize) -> Result<Vec<Pair>> {
    let bytes = text.as_bytes();
    let (mut pos, mut out) = (at, Vec::new());
    while pos < bytes.len() {
        let stop = |from: usize| (from..bytes.len()).find(|&i| bytes[i] == b';');
        let eq = (pos..bytes.len()).find(|&i| bytes[i] == b'=' || bytes[i] == b';');
        let Some(eq) = eq.filter(|&i| bytes[i] == b'=') else {
            let next = stop(pos).unwrap_or(bytes.len());
            ensure!(text[pos..next].trim().is_empty(), "the text at byte {pos} has no =");
            pos = next + 1;
            continue;
        };
        let key = text[pos..eq].trim().to_ascii_lowercase();
        let start = eq + 1;
        let (value, end) = if bytes.get(start) == Some(&b'{') {
            quoted(text, start, b'{')?
        } else {
            let end = stop(start).unwrap_or(bytes.len());
            (text[start..end].to_owned(), end)
        };
        ensure!(end == bytes.len() || bytes[end] == b';', "text after a closing brace at {end}");
        out.push(Pair { key, value, range: start..end });
        pos = end + 1;
    }
    Ok(out)
}

/// The `tcp:` prefix as written, the host, and the port (1433 when absent). `at` is where the
/// value starts: errors give that and never the text, which can hold a mistyped password.
fn parse_server(value: &str, at: usize) -> Result<(String, String, u16)> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    ensure!(
        !["np:", "lpc:", "via:"].iter().any(|p| lower.starts_with(p)),
        "Server at byte {at}: only TCP is supported (no np:, lpc:, or via: protocol)"
    );
    let skip = if lower.starts_with("tcp:") { 4 } else { 0 };
    let (prefix, rest) = value.split_at(skip);
    ensure!(
        !rest.contains('\\'),
        "Server at byte {at}: named instances and pipes need the SQL Server Browser, which is \
         not supported. Give host,port"
    );
    let (host, port) = match rest.rsplit_once(',') {
        Some((host, port)) => (host.trim(), Some(port.trim())),
        None => (rest.trim(), None),
    };
    let port = match port {
        None => 1433,
        Some(text) => (text.parse::<u16>().ok().filter(|p| *p != 0))
            .with_context(|| format!("Server at byte {at}: bad port"))?,
    };
    // `(local)` and `.` mean this machine, and the proxy reaches it over IPv4 loopback.
    let host = if host.eq_ignore_ascii_case("(local)") || host == "." { "127.0.0.1" } else { host };
    ensure!(!host.is_empty(), "Server at byte {at}: no host");
    ensure!(
        !host.contains(':') || host.parse::<Ipv6Addr>().is_ok(),
        "Server at byte {at}: write host,port with a comma, not host:port"
    );
    Ok((prefix.to_owned(), host.to_owned(), port))
}

/// Splits `text` at the `;` outside quotes. A value may be quoted with `'` or `"` (a doubled
/// quote is a literal quote) or braced as `{...}` (`}}` is a literal `}`).
fn pairs(text: &str) -> Result<Vec<Pair>> {
    let bytes = text.as_bytes();
    let (len, mut pos) = (bytes.len(), 0);
    let mut out = Vec::new();
    while pos < len {
        let eq = (pos..len).find(|&at| bytes[at] == b'=' || bytes[at] == b';').unwrap_or(len);
        if eq == len || bytes[eq] == b';' {
            ensure!(text[pos..eq].trim().is_empty(), "the text at byte {pos} has no =");
            pos = eq + 1;
            continue;
        }
        let key: String = text[pos..eq].chars().filter(|c| !c.is_whitespace()).collect();
        let start = (eq + 1..len).find(|&at| !bytes[at].is_ascii_whitespace()).unwrap_or(len);
        let (value, end) = match bytes.get(start) {
            Some(&open) if matches!(open, b'\'' | b'"' | b'{') => quoted(text, start, open)?,
            _ => {
                let stop = (start..len).find(|&at| bytes[at] == b';').unwrap_or(len);
                let raw = text[start..stop].trim_end();
                (raw.to_owned(), start + raw.len())
            }
        };
        out.push(Pair { key: key.to_lowercase(), value, range: start..end });
        let next = (end..len).find(|&at| !bytes[at].is_ascii_whitespace()).unwrap_or(len);
        ensure!(next == len || bytes[next] == b';', "text after a closing quote at byte {next}");
        pos = next + 1;
    }
    Ok(out)
}

/// The text of the quoted value that starts at `start`, and the offset after its closing quote.
fn quoted(s: &str, start: usize, open: u8) -> Result<(String, usize)> {
    let close = if open == b'{' { b'}' } else { open };
    let b = s.as_bytes();
    let (mut value, mut m) = (String::new(), start + 1);
    while m < b.len() {
        if b[m] == close {
            if b.get(m + 1) != Some(&close) {
                return Ok((value, m + 1));
            }
            m += 1;
        }
        let ch = s[m..].chars().next().unwrap_or_default();
        value.push(ch);
        m += ch.len_utf8();
    }
    bail!("a quote that opens at byte {start} is not closed")
}
