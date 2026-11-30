//! What the remote stores share: one HTTP client, bounded responses, the
//! credential cache, and small parsers for metadata responses.

use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use reqwest::blocking::{Client, RequestBuilder};

use super::SinkError;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Metadata servers are local, so a slow answer means there is none.
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);
/// A capture or one page of a list.
pub(super) const OBJECT_BYTES: usize = reproit_record::limits::CAPTURE_BYTES;
/// A credential response or a key file.
pub(super) const CREDENTIAL_BYTES: usize = 64 * 1024;
/// Credentials are fetched again this long before they expire.
const REFRESH_BEFORE: Duration = Duration::from_secs(300);

/// Reads an environment variable. Tests give a fixed map instead of the
/// process environment.
pub(super) type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub(super) fn process_env() -> Env {
    Arc::new(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

/// Made on first use: a blocking client must not be made on an async
/// runtime thread, and the SDK opens the store during startup.
pub(super) fn client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| {
                    // Usually no CA certificates: TLS roots come from the OS.
                    // Said once, because every capture then goes to the spool.
                    eprintln!(
                        "reproit: the sink client cannot start ({e}): install CA certificates"
                    );
                    e.to_string()
                })
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// A status and a body, or why the request failed.
pub(super) type Response = Result<(StatusCode, Vec<u8>), String>;

/// Sends a request and reads at most `limit` body bytes. The error text
/// never contains the URL, because a URL can hold a SAS token.
pub(super) fn send(request: RequestBuilder, limit: usize) -> Response {
    let response = request.send().map_err(|e| e.without_url().to_string())?;
    let status = response.status();
    let mut body = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|e| format!("cannot read the response: {}", e.kind()))?;
    if body.len() > limit {
        return Err(format!("the response is larger than {limit} bytes"));
    }
    Ok((status, body))
}

/// A response body with a success status, or an error with the status and
/// the start of the body.
pub(super) fn checked(
    sink: &'static str,
    method: &str,
    key: &str,
    result: Response,
) -> Result<Vec<u8>, SinkError> {
    let error = |reason| SinkError::Request {
        sink,
        method: method.to_owned(),
        key: key.to_owned(),
        reason,
    };
    let (status, body) = result.map_err(error)?;
    if !status.is_success() {
        let text: String = String::from_utf8_lossy(&body).chars().take(300).collect();
        return Err(error(format!("status {status}: {text}")));
    }
    Ok(body)
}

/// A credential request with the metadata timeout. Only the status goes
/// into an error, because a credential body is secret.
pub(super) fn credential(request: RequestBuilder) -> Result<Vec<u8>, String> {
    let (status, body) = send(request.timeout(METADATA_TIMEOUT), CREDENTIAL_BYTES)?;
    if !status.is_success() {
        return Err(format!("status {status}"));
    }
    Ok(body)
}

/// A URL from the environment or a key file must be HTTP or HTTPS.
pub(super) fn http_url(name: &str, value: &str) -> Result<String, String> {
    if value.starts_with("http://") || value.starts_with("https://") {
        Ok(value.trim_end_matches('/').to_owned())
    } else {
        Err(format!("{name} is not an http:// or https:// URL"))
    }
}

/// Reads a small file named by an environment variable.
pub(super) fn read_small(path: &str) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("cannot open {path}: {e}"))?;
    let mut text = String::new();
    file.take(CREDENTIAL_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read {path}: {e}"))?;
    if text.len() > CREDENTIAL_BYTES {
        return Err(format!("{path} is larger than {CREDENTIAL_BYTES} bytes"));
    }
    Ok(text)
}

/// A credential and the time it expires, fetched again before then.
pub(super) struct Cached<T>(Mutex<Option<(T, Option<SystemTime>)>>);

pub(super) type Expiring<T> = (T, Option<SystemTime>);

impl<T: Clone> Cached<T> {
    pub(super) fn new() -> Cached<T> {
        Cached(Mutex::new(None))
    }

    pub(super) fn get(
        &self,
        fetch: impl FnOnce() -> Result<Expiring<T>, SinkError>,
    ) -> Result<T, SinkError> {
        let mut cached = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((value, expiry)) = cached.as_ref()
            && expiry.is_none_or(|at| at > SystemTime::now() + REFRESH_BEFORE)
        {
            return Ok(value.clone());
        }
        let fresh = fetch()?;
        let value = fresh.0.clone();
        *cached = Some(fresh);
        Ok(value)
    }
}

/// An OAuth token response from GCP or Azure: `access_token`, and
/// `expires_in` or `expires_on` in seconds as a number or a string.
pub(super) fn bearer_token(body: &[u8]) -> Result<Expiring<String>, String> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "the token response is not JSON".to_owned())?;
    let token = value["access_token"]
        .as_str()
        .filter(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or("the token response has no valid access_token")?;
    let seconds = |field: &str| match &value[field] {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    };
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
    if !shape {
        return None;
    }
    let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    // Days from 1970-01-01 to the date in the proleptic Gregorian calendar.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second.min(60);
    Some(UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).ok()?))
}

/// The text of each `<tag>` element, with the XML escapes undone.
pub(super) fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(open.as_str())
        .skip(1)
        .filter_map(|part| part.split_once(close.as_str()).map(|(value, _)| value))
        .map(|value| {
            value
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&")
        })
        .collect()
}

/// Percent-encodes all bytes except the unreserved ones, and `/` when
/// `keep_slash` is true.
pub(super) fn encode(text: &str, keep_slash: bool) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            b'/' if keep_slash => "/".to_owned(),
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The object name of `key` under `prefix`.
pub(super) fn object_name(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}/{key}")
    }
}

/// The names under `prefix`, without it.
pub(super) fn relative(prefix: &str, names: Vec<String>) -> Vec<String> {
    let strip = object_name(prefix, "");
    names
        .into_iter()
        .filter_map(|name| name.strip_prefix(strip.as_str()).map(str::to_owned))
        .collect()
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
        let cache = Cached::new();
        let mut fetches = 0;
        let soon = Some(SystemTime::now() + Duration::from_secs(60));
        for _ in 0..2 {
            cache
                .get(|| {
                    fetches += 1;
                    Ok((1, soon))
                })
                .unwrap();
        }
        assert_eq!(fetches, 2);
        let later = Some(SystemTime::now() + Duration::from_secs(3_600));
        cache.get(|| Ok((2, later))).unwrap();
        assert_eq!(cache.get(|| Ok((3, later))).unwrap(), 2);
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
