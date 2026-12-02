//! What the remote stores share: one HTTP client, bounded responses, the
//! credential cache, and small parsers for metadata responses.

use std::error::Error;
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reproit_record::config::Sink;
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::redirect::Policy;
use reqwest::{Certificate, StatusCode};

use super::SinkError;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Metadata servers are local, so a slow answer means there is none.
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);
/// A capture or one page of a list.
pub(super) const OBJECT_BYTES: usize = reproit_record::limits::CAPTURE_BYTES;
/// A credential response or a key file.
pub(super) const CREDENTIAL_BYTES: usize = 64 * 1024;
const REFRESH_BEFORE: Duration = Duration::from_secs(300);
/// The instance metadata service of EC2 and Azure.
pub(super) const IMDS: &str = "http://169.254.169.254";

/// Reads an environment variable. Tests give a fixed map instead of the
/// process environment.
pub(super) type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub(super) fn process_env() -> Env {
    Arc::new(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

/// Made on first use: a blocking client must not be made on an async
/// runtime thread, and the SDK opens the store during startup. The Mozilla
/// roots join the system roots, because a slim image has no CA package.
pub(super) fn client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    let made = CLIENT.get_or_init(|| {
        let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter();
        let roots = roots.filter_map(|der| Certificate::from_der(der).ok());
        let builder = Client::builder().connect_timeout(CONNECT_TIMEOUT);
        let builder = builder.timeout(REQUEST_TIMEOUT).redirect(Policy::none());
        builder.tls_certs_merge(roots).build().map_err(|e| {
            // Said once, because every capture then goes to the spool.
            eprintln!("reproit: the sink client cannot start: {}", innermost(&e));
            innermost(&e)
        })
    });
    made.as_ref().map_err(Clone::clone)
}

/// Why a request got no response, which selects the hint of the error.
pub(super) enum Cause {
    Connect,
    Tls,
    Other,
}

pub(super) struct Failure(pub(super) Cause, pub(super) String);

impl From<String> for Failure {
    fn from(text: String) -> Failure {
        Failure(Cause::Other, text)
    }
}

pub(super) type Response = Result<(StatusCode, Vec<u8>), Failure>;

fn causes<'a>(error: &'a (dyn Error + 'static)) -> impl Iterator<Item = &'a (dyn Error + 'static)> {
    std::iter::successors(Some(error), |&e| e.source())
}

/// The innermost cause names the problem, and not the URL.
fn innermost(error: &(dyn Error + 'static)) -> String {
    causes(error).last().unwrap_or(error).to_string()
}

/// A rustls error reaches the client as an `InvalidData` I/O error, which
/// can sit inside another I/O error that hides it from `source`.
fn is_tls(error: &(dyn Error + 'static)) -> bool {
    let mut io = error.downcast_ref::<std::io::Error>();
    while let Some(error) = io {
        if error.kind() == std::io::ErrorKind::InvalidData {
            return true;
        }
        io = error.get_ref().and_then(|inner| inner.downcast_ref());
    }
    false
}

/// Sends a request and reads at most `limit` body bytes. The error text
/// never contains the URL, because a URL can hold a SAS token.
pub(super) fn send(request: RequestBuilder, limit: usize) -> Response {
    let response = request.send().map_err(|e| {
        let cause = match (causes(&e).any(is_tls), e.is_connect()) {
            (true, _) => Cause::Tls,
            (false, true) => Cause::Connect,
            (false, false) => Cause::Other,
        };
        Failure(cause, innermost(&e.without_url()))
    })?;
    let (status, mut body) = (response.status(), Vec::new());
    (response.take(limit as u64 + 1).read_to_end(&mut body))
        .map_err(|e| format!("cannot read the response: {}", e.kind()))?;
    let fits = (body.len() <= limit).then_some((status, body));
    Ok(fits.ok_or_else(|| format!("the response is larger than {limit} bytes"))?)
}

/// A credential request with the metadata timeout. Only the status goes
/// into an error, because a credential body is secret.
pub(super) fn credential(request: RequestBuilder) -> Result<Vec<u8>, String> {
    let sent = send(request.timeout(METADATA_TIMEOUT), CREDENTIAL_BYTES);
    let (status, body) = sent.map_err(|failure| failure.1)?;
    let body = status.is_success().then_some(body);
    body.ok_or_else(|| format!("status {status}"))
}

/// A POST of a URL-encoded form, which STS and OAuth token endpoints take.
pub(super) fn post_form(url: String, form: String) -> Result<RequestBuilder, String> {
    let request = client()?.post(url).body(form);
    Ok(request.header("content-type", "application/x-www-form-urlencoded"))
}

/// A URL from the environment or a key file must be HTTP or HTTPS.
pub(super) fn http_url(name: &str, value: &str) -> Result<String, String> {
    let url = value.starts_with("http://") || value.starts_with("https://");
    let url = url.then(|| value.trim_end_matches('/').to_owned());
    url.ok_or_else(|| format!("{name} is not an http:// or https:// URL"))
}

/// The URL in the variable `name`, or else `default`.
pub(super) fn env_url(env: &Env, name: &str, default: &str) -> Result<String, String> {
    http_url(name, env(name).as_deref().unwrap_or(default))
}

/// An endpoint URL, and the setting it came from: `None` for the default.
pub(super) type Endpoint = (String, Option<&'static str>);

/// `[sink] endpoint`, then the first variable in `names` that is set, then
/// `default`. Errors show the URL, so it must have no user or query.
pub(super) fn endpoint(
    sink: &Sink,
    env: &Env,
    names: &[&'static str],
    default: &str,
) -> Result<Endpoint, SinkError> {
    let set = names
        .iter()
        .find_map(|name| Some((env(name)?, Some(*name))));
    let (url, origin) = match &sink.endpoint {
        Some(url) => (url.clone(), Some("[sink] endpoint")),
        None => set.unwrap_or_else(|| (default.to_owned(), None)),
    };
    let valid = |u: &reqwest::Url| {
        let parts = u.username().is_empty() && u.password().is_none() && u.query().is_none();
        parts && u.fragment().is_none() && matches!(u.scheme(), "http" | "https")
    };
    let name = origin.unwrap_or("the endpoint");
    let error = format!("{name} is not an http:// or https:// URL without a user or query");
    let parsed = reqwest::Url::parse(&url).ok().filter(valid);
    parsed.ok_or(SinkError::Config(error))?;
    Ok((url.trim_end_matches('/').to_owned(), origin))
}

/// A key file or token file, bounded like a credential response.
pub(super) fn read_small(path: &str) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("cannot open {path}: {e}"))?;
    let (mut file, mut text) = (file.take(CREDENTIAL_BYTES as u64 + 1), String::new());
    file.read_to_string(&mut text)
        .map_err(|e| format!("cannot read {path}: {e}"))?;
    let fits = (text.len() <= CREDENTIAL_BYTES).then_some(text);
    fits.ok_or_else(|| format!("{path} is larger than {CREDENTIAL_BYTES} bytes"))
}

pub(super) type Expiring<T> = (T, Option<SystemTime>);
/// A fetched credential and its expiry, or why it could not be fetched.
pub(super) type Fetched<T> = Result<Expiring<T>, String>;

/// One cloud's credential, fetched from `Env` again `REFRESH_BEFORE` it
/// expires. An error names the cloud and never holds a secret.
pub(super) struct Cached<T>(&'static str, Env, Mutex<Option<Expiring<T>>>);

impl<T: Clone> Cached<T> {
    pub(super) fn new(cloud: &'static str, env: Env) -> Cached<T> {
        Cached(cloud, env, Mutex::new(None))
    }

    pub(super) fn get(&self, fetch: impl FnOnce(&Env) -> Fetched<T>) -> Result<T, String> {
        let mut cached = self.2.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((value, expiry)) = cached.as_ref()
            && expiry.is_none_or(|at| at > SystemTime::now() + REFRESH_BEFORE)
        {
            return Ok(value.clone());
        }
        let fresh = fetch(&self.1).map_err(|e| format!("credentials: {}: {e}", self.0))?;
        Ok(cached.insert(fresh).0.clone())
    }
}

pub(super) fn bearer(request: RequestBuilder, from: &str) -> Fetched<String> {
    bearer_token(&credential(request).map_err(|e| format!("{from}: {e}"))?)
}

/// An OAuth token response from GCP or Azure: `access_token`, and
/// `expires_in` or `expires_on` in seconds as a number or a string.
pub(super) fn bearer_token(body: &[u8]) -> Fetched<String> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "the token response is not JSON".to_owned())?;
    let token = (value["access_token"].as_str())
        .filter(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or("the token response has no valid access_token")?;
    let text = |field: &str| value[field].as_str()?.parse().ok();
    let seconds = |field: &str| value[field].as_u64().or_else(|| text(field));
    let expiry = match (seconds("expires_in"), seconds("expires_on")) {
        (Some(after), _) => SystemTime::now() + Duration::from_secs(after),
        (None, Some(at)) => UNIX_EPOCH + Duration::from_secs(at),
        (None, None) => return Err("the token response has no expiry".into()),
    };
    Ok((format!("Bearer {token}"), Some(expiry)))
}

/// Parses `YYYY-MM-DDTHH:MM:SS` with an optional fraction and a `Z`.
pub(super) fn parse_utc(text: &str) -> Option<SystemTime> {
    let bytes = text.as_bytes();
    let shape = bytes.len() >= 20
        && text.ends_with('Z')
        && [4, 7, 10, 13, 16].map(|i| bytes[i]) == *b"--T::";
    let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let valid = shape && (1..=12).contains(&month) && (1..=31).contains(&day);
    (valid && hour <= 23 && minute <= 59).then_some(())?;
    // Days from 1970-01-01 to the date in the proleptic Gregorian calendar.
    let y = if month <= 2 { year - 1 } else { year };
    let (era, year_of_era) = (y.div_euclid(400), y.rem_euclid(400));
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second.min(60);
    Some(UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).ok()?))
}

/// The text of each `<tag>` element, with the XML escapes undone.
pub(super) fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let values = xml.split(open.as_str()).skip(1);
    let values = values.filter_map(|part| Some(part.split_once(close.as_str())?.0));
    let unescape = |value: &str| {
        let value = value.replace("&lt;", "<").replace("&gt;", ">");
        let value = value.replace("&quot;", "\"").replace("&apos;", "'");
        value.replace("&amp;", "&")
    };
    values.map(unescape).collect()
}

/// Percent-encodes all bytes except the unreserved ones, and `/` when
/// `keep_slash` is true.
pub(super) fn encode(text: &str, keep_slash: bool) -> String {
    let keep = |b: u8| b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || keep_slash && b == b'/';
    let (kept, escaped) = (|b| char::from(b).to_string(), |b| format!("%{b:02X}"));
    let byte = |b| if keep(b) { kept(b) } else { escaped(b) };
    text.bytes().map(byte).collect()
}

/// `&name=value` with the value percent-encoded, or nothing without a value.
pub(super) fn param(name: &str, value: Option<&str>) -> String {
    let encoded = value.map(|value| format!("&{name}={}", encode(value, false)));
    encoded.unwrap_or_default()
}

#[cfg(test)]
pub(super) mod stub {
    //! A small HTTP server that answers from a handler and records each
    //! request head, so tests can check the headers that were sent.

    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use super::Env;

    pub struct Stub {
        pub url: String,
        pub heads: Arc<Mutex<Vec<String>>>,
    }

    impl Stub {
        /// The recorded requests that start with `line`, lowercased.
        pub fn requests(&self, line: &str) -> Vec<String> {
            let heads = self.heads.lock().unwrap();
            heads
                .iter()
                .map(|head| head.to_ascii_lowercase())
                .filter(|head| head.starts_with(line))
                .collect()
        }
    }

    /// Starts a server. The handler gets the request line and returns a
    /// status and a body.
    pub fn serve(handler: impl Fn(&str) -> (u16, String) + Send + 'static) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let heads = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&heads);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                head.push_str(&String::from_utf8_lossy(&body));
                let (status, answer) = handler(head.lines().next().unwrap_or_default());
                recorded.lock().unwrap().push(head);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    answer.len(),
                    answer
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        Stub { url, heads }
    }

    pub fn env(pairs: &[(&str, &str)]) -> Env {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Arc::new(move |name| map.get(name).cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_times_parse() {
        let at = parse_utc("2026-11-30T12:00:05Z").unwrap();
        assert_eq!(
            at.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_796_040_005
        );
        assert!(parse_utc("2026-11-30T12:00:05.123Z").is_some());
        assert!(parse_utc("2026-13-30T12:00:05Z").is_none());
        assert!(parse_utc("yesterday").is_none());
    }

    #[test]
    fn cached_values_refresh_before_expiry() {
        let cache = Cached::new("test", stub::env(&[]));
        let mut fetches = 0;
        let soon = Some(SystemTime::now() + Duration::from_secs(60));
        for _ in 0..2 {
            cache
                .get(|_| {
                    fetches += 1;
                    Ok((1, soon))
                })
                .unwrap();
        }
        assert_eq!(fetches, 2);
        let later = Some(SystemTime::now() + Duration::from_secs(3_600));
        cache.get(|_| Ok((2, later))).unwrap();
        assert_eq!(cache.get(|_| Ok((3, later))).unwrap(), 2);
    }

    #[test]
    fn token_responses_are_checked() {
        let (token, expiry) = bearer_token(br#"{"access_token":"t","expires_in":"60"}"#).unwrap();
        assert_eq!(token, "Bearer t");
        assert!(expiry.unwrap() > SystemTime::now());
        assert!(bearer_token(br#"{"access_token":"a b","expires_in":60}"#).is_err());
        assert!(bearer_token(br#"{"access_token":"t"}"#).is_err());
    }
}
