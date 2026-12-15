//! An S3-compatible bucket: path-style URLs and `SigV4` header signing. Path style keeps a
//! bucket name with a dot valid for TLS and works with `MinIO` and other S3 clones.

use std::fmt::Write as _;
use std::time::Duration;

use hmac::{Hmac, Mac};
use reqwest::Method;
use sha2::{Digest, Sha256};

use crate::EngineError;

/// The largest object or listing page the sink reads, so a bad server cannot exhaust memory.
pub(crate) const MAX_RESPONSE_BYTES: usize = 512 * 1024 * 1024;
/// Listing pages hold up to 1,000 keys each, so this allows 10 million objects.
const MAX_LIST_PAGES: usize = 10_000;

#[derive(Clone, Debug)]
pub struct S3Config {
    /// `https://host[:port]`, or a bare host for HTTPS. `http://` is for local test servers.
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    /// Put before every object name, for example `captures/`.
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

pub struct S3Sink {
    // Boxed so that `Sink` stays small next to its `Local` variant.
    inner: Box<Inner>,
}

struct Inner {
    config: S3Config,
    origin: String,
    host: String,
    client: Result<reqwest::Client, String>,
}

impl std::fmt::Debug for S3Sink {
    // Credentials must never reach a log through a debug print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "S3Sink({}/{})", self.inner.origin, self.inner.config.bucket)
    }
}

impl S3Sink {
    /// A client failure (TLS setup) surfaces on the first request, so that this stays infallible.
    #[must_use]
    pub fn new(config: S3Config) -> Self {
        let endpoint = config.endpoint.trim_end_matches('/');
        let (scheme, rest) = endpoint.split_once("://").unwrap_or(("https", endpoint));
        let authority = rest.split('/').next().unwrap_or_default();
        let default_port = if scheme == "http" { ":80" } else { ":443" };
        let host = authority.strip_suffix(default_port).unwrap_or(authority);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .build()
            .map_err(|e| e.to_string());
        let inner =
            Inner { origin: format!("{scheme}://{host}"), host: host.to_owned(), config, client };
        Self { inner: Box::new(inner) }
    }

    fn object_path(&self, name: &str) -> String {
        let key = format!("{}{name}", self.inner.config.prefix);
        format!("/{}/{}", encode(&self.inner.config.bucket, false), encode(&key, true))
    }

    pub(crate) async fn put(&self, name: &str, bytes: Vec<u8>) -> Result<(), EngineError> {
        self.send(Method::PUT, &self.object_path(name), Vec::new(), bytes).await.map(drop)
    }

    pub(crate) async fn get(&self, name: &str) -> Result<Vec<u8>, EngineError> {
        self.send(Method::GET, &self.object_path(name), Vec::new(), Vec::new()).await
    }

    pub(crate) async fn delete(&self, name: &str) -> Result<(), EngineError> {
        self.send(Method::DELETE, &self.object_path(name), Vec::new(), Vec::new()).await.map(drop)
    }

    /// Object names under the prefix, with the prefix removed. Follows continuation tokens.
    pub(crate) async fn list(&self) -> Result<Vec<String>, EngineError> {
        let path = format!("/{}", encode(&self.inner.config.bucket, false));
        let mut names = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let mut query = vec![
                ("list-type".to_owned(), "2".to_owned()),
                ("prefix".to_owned(), self.inner.config.prefix.clone()),
            ];
            if let Some(token) = token.take() {
                query.push(("continuation-token".to_owned(), token));
            }
            let page = self.send(Method::GET, &path, query, Vec::new()).await?;
            let page = String::from_utf8_lossy(&page);
            for key in xml_values(&page, "Key") {
                if let Some(name) = key.strip_prefix(&self.inner.config.prefix) {
                    names.push(name.to_owned());
                }
            }
            token = xml_values(&page, "NextContinuationToken").into_iter().next();
            if token.is_none() {
                return Ok(names);
            }
        }
        Err(EngineError::Transport("the listing has too many pages".to_owned()))
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        query: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, EngineError> {
        let client = self.inner.client.as_ref().map_err(|e| EngineError::Transport(e.clone()))?;
        let amz_date = amz_date(crate::now_ms() / 1000);
        let payload = hex::encode(Sha256::digest(&body));
        let mut headers = vec![
            ("host".to_owned(), self.inner.host.clone()),
            ("x-amz-content-sha256".to_owned(), payload.clone()),
            ("x-amz-date".to_owned(), amz_date.clone()),
        ];
        if let Some(token) = &self.inner.config.session_token {
            headers.push(("x-amz-security-token".to_owned(), token.clone()));
        }
        let authorization = sigv4_authorization(&SigningInput {
            method: method.as_str(),
            path,
            query: &query,
            headers: &headers,
            payload_sha256: &payload,
            amz_date: &amz_date,
            region: &self.inner.config.region,
            service: "s3",
            access_key_id: &self.inner.config.access_key_id,
            secret_access_key: &self.inner.config.secret_access_key,
        });
        let url = format!("{}{path}{}", self.inner.origin, query_string(&query));
        let mut request = client.request(method, url).body(body);
        // reqwest sets `host` itself from the URL, with the same value.
        for (name, value) in headers.iter().filter(|(n, _)| n != "host") {
            request = request.header(name, value);
        }
        let response = request
            .header("authorization", authorization)
            .send()
            .await
            .map_err(|e| EngineError::Transport(e.to_string()))?;
        let status = response.status().as_u16();
        let bytes = read_bounded(response, MAX_RESPONSE_BYTES).await?;
        let text: String = String::from_utf8_lossy(&bytes).chars().take(300).collect();
        let code = xml_values(&text, "Code").into_iter().next();
        // Only a missing object is "not found" (a HEAD reply has no code). A missing bucket is a
        // storage error that names the bucket.
        let missing = status == 404 && code.as_ref().is_none_or(|c| c == "NoSuchKey");
        match status {
            200..=299 => Ok(bytes),
            _ if missing => Err(EngineError::NotFound(path.to_owned())),
            _ => Err(EngineError::S3 {
                status,
                message: format!("bucket {}: {}", self.inner.config.bucket, code.unwrap_or(text)),
            }),
        }
    }
}

/// A read error leaves the URL out, since a presigned URL holds a signature.
pub(crate) async fn read_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, EngineError> {
    let mut out = Vec::new();
    while let Some(chunk) =
        response.chunk().await.map_err(|e| EngineError::Transport(e.without_url().to_string()))?
    {
        if out.len() + chunk.len() > max_bytes {
            return Err(EngineError::Transport("the response is too large".to_owned()));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// What `SigV4` signs. `path` is the already encoded canonical URI. `headers` have lowercase
/// names and are all signed. `query` is raw and gets encoded here.
pub struct SigningInput<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: &'a [(String, String)],
    pub headers: &'a [(String, String)],
    pub payload_sha256: &'a str,
    /// `YYYYMMDDTHHMMSSZ`.
    pub amz_date: &'a str,
    pub region: &'a str,
    pub service: &'a str,
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
}

/// The `Authorization` header value for a request, per AWS Signature Version 4.
#[must_use]
pub fn sigv4_authorization(input: &SigningInput<'_>) -> String {
    let mut headers: Vec<(String, String)> = input
        .headers
        .iter()
        .map(|(n, v)| (n.to_ascii_lowercase(), v.split_whitespace().collect::<Vec<_>>().join(" ")))
        .collect();
    headers.sort();
    let signed: Vec<&str> = headers.iter().map(|(n, _)| n.as_str()).collect();
    let signed = signed.join(";");
    let canonical_headers = headers.iter().fold(String::new(), |mut out, (n, v)| {
        let _ = writeln!(out, "{n}:{v}");
        out
    });
    let canonical = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{signed}\n{}",
        input.method,
        input.path,
        query_string(input.query).trim_start_matches('?'),
        input.payload_sha256
    );
    let date = input.amz_date.get(..8).unwrap_or_default();
    let scope = format!("{date}/{}/{}/aws4_request", input.region, input.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        input.amz_date,
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let secret = format!("AWS4{}", input.secret_access_key);
    let key = [date, input.region, input.service, "aws4_request"]
        .iter()
        .fold(secret.into_bytes(), |key, part| hmac(&key, part.as_bytes()));
    let signature = hex::encode(hmac(&key, to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
        input.access_key_id
    )
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    // HMAC takes a key of any length, so `new_from_slice` cannot fail here.
    let mut mac = <Hmac<Sha256>>::new_from_slice(key).unwrap_or_else(|_| unreachable!());
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// `?a=1&b=2` with `SigV4` encoding and sorting, or empty.
fn query_string(query: &[(String, String)]) -> String {
    let mut pairs: Vec<String> =
        query.iter().map(|(k, v)| format!("{}={}", encode(k, false), encode(v, false))).collect();
    if pairs.is_empty() {
        return String::new();
    }
    pairs.sort();
    format!("?{}", pairs.join("&"))
}

/// URI encoding as `SigV4` defines it: every byte but unreserved ones, and `/` when asked.
fn encode(text: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (keep_slash && byte == b'/')
        {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// The text of every `<tag>...</tag>`, with XML escapes undone.
fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else { break };
        let value = rest[..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&");
        out.push(value);
        rest = &rest[end + close.len()..];
    }
    out
}

/// `YYYYMMDDTHHMMSSZ` for a Unix time in seconds (UTC, proleptic Gregorian).
fn amz_date(unix_secs: u64) -> String {
    let (days, secs) = (unix_secs / 86_400, unix_secs % 86_400);
    // Howard Hinnant's days-to-civil algorithm, shifted so eras start on 0000-03-01.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}
