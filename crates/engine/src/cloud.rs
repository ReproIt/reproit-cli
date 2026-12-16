//! Repro It Cloud: sealed blobs go straight to the org bucket through presigned URLs, and the
//! Cloud API gets only redacted metadata. The capture key never leaves this process. Read blobs
//! are cached in a local folder, so a second replay needs no network.

use std::path::PathBuf;
use std::time::Duration;

use reproit_record::{Capture, CaptureId, TraceId};
use serde_json::{Value, json};

use crate::s3::read_bounded;
use crate::sink::{MAX_FLUSHES, check_name, list_dir, local};
use crate::{EngineError, Redactor};

/// The Cloud API limits for metadata text, in characters.
const MAX_FINGERPRINT: usize = 128;
const MAX_TEXT: usize = 500;
/// The most results that the Cloud API takes in one check report.
const MAX_REPORT: usize = 1_000;
/// The largest JSON reply the client reads from the Cloud API.
const MAX_API_BYTES: usize = 8 * 1024 * 1024;
/// A flush poll gets this long past its wait for the reply to arrive.
const FLUSH_REPLY_SLACK: Duration = Duration::from_secs(10);

/// One check result for `POST /v1/checks/report`.
pub struct CheckReport {
    pub id: String,
    /// `capture` or `trace`.
    pub kind: &'static str,
    pub pass: bool,
}

/// An API client for one org: the base URL and the org API key.
pub struct Cloud {
    url: String,
    api_key: String,
    client: Result<reqwest::Client, String>,
}

impl std::fmt::Debug for Cloud {
    // The API key must never reach a log through a debug print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cloud({})", self.url)
    }
}

impl Cloud {
    /// A client failure (TLS setup) surfaces on the first request, so that this stays infallible.
    #[must_use]
    pub fn new(url: &str, api_key: String) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string());
        Self { url: url.trim_end_matches('/').to_owned(), api_key, client }
    }

    fn client(&self) -> Result<&reqwest::Client, EngineError> {
        self.client.as_ref().map_err(|e| EngineError::Transport(e.clone()))
    }

    /// Calls the Cloud API and returns the JSON reply. A 409 (the capture exists) is success,
    /// so a retried upload is not an error.
    async fn api(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, EngineError> {
        self.api_within(method, path, body, None).await
    }

    /// `api` with a request timeout in place of the client one.
    async fn api_within(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, EngineError> {
        let mut request = self.client()?.request(method, format!("{}{path}", self.url));
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        request = request.bearer_auth(&self.api_key);
        if let Some(body) = body {
            request = request.header("content-type", "application/json").body(body.to_string());
        }
        let response = request.send().await.map_err(|e| EngineError::Transport(e.to_string()))?;
        let status = response.status().as_u16();
        let bytes = read_bounded(response, MAX_API_BYTES).await?;
        match status {
            200..=299 | 409 => Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null)),
            404 => Err(EngineError::NotFound(path.to_owned())),
            _ => Err(EngineError::Cloud {
                status,
                message: String::from_utf8_lossy(&bytes).chars().take(300).collect(),
            }),
        }
    }

    /// The URL of a presigned reply. Only http(s) URLs are followed.
    fn presigned(reply: &Value) -> Result<String, EngineError> {
        let url = reply["url"].as_str().unwrap_or_default();
        if url.starts_with("https://") || url.starts_with("http://") {
            return Ok(url.to_owned());
        }
        Err(EngineError::Transport("the Cloud API gave no presigned URL".to_owned()))
    }

    async fn transfer(&self, put: Option<Vec<u8>>, url: &str) -> Result<Vec<u8>, EngineError> {
        let client = self.client()?;
        let request = match put {
            Some(bytes) => client.put(url).body(bytes),
            None => client.get(url),
        };
        // The presigned URL holds a signature, so the error text leaves it out.
        let response = request.send().await.map_err(reqwest::Error::without_url);
        let response = response.map_err(|e| EngineError::Transport(e.to_string()))?;
        let status = response.status().as_u16();
        let bytes = read_bounded(response, crate::s3::MAX_RESPONSE_BYTES).await?;
        if !(200..300).contains(&status) {
            let message = String::from_utf8_lossy(&bytes).chars().take(300).collect();
            return Err(EngineError::S3 { status, message });
        }
        Ok(bytes)
    }

    /// Uploads the sealed blob, then posts the redacted metadata.
    async fn upload(&self, meta: &Value, sealed: Vec<u8>) -> Result<(), EngineError> {
        // Cloud signs the size into the URL, so the bucket takes no other body.
        let body = json!({"id": meta["id"], "size": sealed.len()});
        let reply = self.api(reqwest::Method::POST, "/v1/captures/upload-url", Some(&body)).await?;
        self.transfer(Some(sealed), &Self::presigned(&reply)?).await?;
        self.api(reqwest::Method::POST, "/v1/captures", Some(meta)).await.map(drop)
    }

    /// The capture IDs of the org, newest first (the Cloud API returns at most 200).
    async fn list(&self, query: &str) -> Result<Vec<String>, EngineError> {
        let rows = self.api(reqwest::Method::GET, &format!("/v1/captures{query}"), None).await?;
        let rows = rows.as_array().ok_or_else(|| {
            EngineError::Transport("the Cloud API capture list is not an array".to_owned())
        })?;
        Ok(rows.iter().filter_map(|r| r["id"].as_str().map(str::to_owned)).collect())
    }

    /// The capture IDs of one trace. The Cloud API finds them at any age, past the list cap.
    ///
    /// # Errors
    /// The request fails or the Cloud API refuses it.
    pub async fn trace_ids(&self, trace: &TraceId) -> Result<Vec<CaptureId>, EngineError> {
        let ids = self.list(&format!("?trace_id={trace}")).await?;
        Ok(ids.into_iter().filter_map(|id| CaptureId::try_from(id).ok()).collect())
    }

    /// The traces whose services must flush their tail buffers since `since_ms`, and the Cloud
    /// clock to pass next time. An ID that is not a trace ID is dropped. With none yet, Cloud
    /// holds the request up to `wait` and answers the moment a failure arrives.
    ///
    /// # Errors
    /// The request fails, the Cloud API refuses it, or the reply has no `now_ms`.
    pub async fn trace_flushes(
        &self,
        since_ms: u64,
        wait: Duration,
    ) -> Result<(u64, Vec<TraceId>), EngineError> {
        let path = format!("/v1/traces/flushes?since_ms={since_ms}&wait_ms={}", wait.as_millis());
        let timeout = Some(wait + FLUSH_REPLY_SLACK);
        let reply = self.api_within(reqwest::Method::GET, &path, None, timeout).await?;
        let bad = || EngineError::Transport("the Cloud API flush reply is malformed".to_owned());
        let now = reply["now_ms"].as_u64().ok_or_else(bad)?;
        let ids = reply["trace_ids"].as_array().ok_or_else(bad)?;
        let ids = ids.iter().take(MAX_FLUSHES).filter_map(Value::as_str);
        Ok((now, ids.filter_map(|id| TraceId::try_from(id.to_owned()).ok()).collect()))
    }

    /// Sets the display name of a capture in Cloud, or clears it with `None`.
    ///
    /// # Errors
    /// Cloud cannot be reached, or does not hold the capture.
    pub async fn rename(&self, id: &CaptureId, name: Option<&str>) -> Result<(), EngineError> {
        let path = format!("/v1/captures/{id}");
        self.api(reqwest::Method::PATCH, &path, Some(&json!({"name": name}))).await.map(drop)
    }

    async fn download(&self, id: &str) -> Result<Vec<u8>, EngineError> {
        let path = format!("/v1/captures/{id}/download-url");
        let reply = self.api(reqwest::Method::GET, &path, None).await?;
        self.transfer(None, &Self::presigned(&reply)?).await
    }

    /// Posts the results of `reproit check` for one commit, in batches that the Cloud API takes.
    ///
    /// # Errors
    /// The request fails or the Cloud API refuses it.
    pub async fn report(
        &self,
        commit: &str,
        branch: &str,
        results: &[CheckReport],
    ) -> Result<(), EngineError> {
        let results: Vec<Value> = results
            .iter()
            .map(|r| {
                let result = if r.pass { "pass" } else { "regression" };
                json!({"id": r.id, "kind": r.kind, "result": result})
            })
            .collect();
        for batch in results.chunks(MAX_REPORT) {
            let body = json!({"commit": commit, "branch": branch, "results": batch});
            self.api(reqwest::Method::POST, "/v1/checks/report", Some(&body)).await?;
        }
        Ok(())
    }
}

/// The cloud sink: the API client, the local blob cache, and the redactor for metadata.
pub struct CloudSink {
    inner: Box<(Cloud, PathBuf, Redactor)>,
}

impl std::fmt::Debug for CloudSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CloudSink({:?})", self.inner.0)
    }
}

impl CloudSink {
    #[must_use]
    pub fn new(cloud: Cloud, cache: PathBuf, redactor: Redactor) -> Self {
        Self { inner: Box::new((cloud, cache, redactor)) }
    }

    pub(crate) fn cache(&self) -> &PathBuf {
        &self.inner.1
    }

    pub(crate) fn cloud(&self) -> &Cloud {
        &self.inner.0
    }

    /// Caches the sealed blob, then uploads it with its metadata. The cache write comes first,
    /// so that a Cloud outage still leaves the capture on this host.
    pub(crate) async fn save(&self, capture: &Capture, sealed: Vec<u8>) -> Result<(), EngineError> {
        let name = format!("{}.cap", capture.id);
        crate::sink::write_atomic(self.cache(), &name, &sealed).await?;
        self.inner.0.upload(&metadata(&self.inner.2, capture), sealed).await
    }

    /// Other objects (record stats) stay in the local cache only.
    pub(crate) async fn put(&self, name: &str, bytes: &[u8]) -> Result<(), EngineError> {
        crate::sink::write_atomic(self.cache(), name, bytes).await
    }

    pub(crate) async fn get(&self, name: &str) -> Result<Vec<u8>, EngineError> {
        match local(name, tokio::fs::read(self.cache().join(name)).await) {
            Err(EngineError::NotFound(_)) => {}
            cached => return cached,
        }
        let Some(id) = name.strip_suffix(".cap") else {
            return Err(EngineError::NotFound(name.to_owned()));
        };
        let bytes = self.inner.0.download(id).await.map_err(|err| match err {
            EngineError::NotFound(_) => EngineError::NotFound(id.to_owned()),
            other => other,
        })?;
        crate::sink::write_atomic(self.cache(), name, &bytes).await?;
        Ok(bytes)
    }

    /// Deletes the capture in Repro It Cloud (row and blob), then in the local cache. When
    /// Cloud cannot be reached, the cached copy stays.
    pub(crate) async fn delete(&self, name: &str) -> Result<(), EngineError> {
        let id = name.strip_suffix(".cap").ok_or_else(|| EngineError::NotFound(name.to_owned()))?;
        let path = format!("/v1/captures/{id}");
        let deleted = match self.inner.0.api(reqwest::Method::DELETE, &path, None).await {
            Ok(_) => Ok(()),
            Err(EngineError::NotFound(_)) => Err(EngineError::NotFound(id.to_owned())),
            Err(other) => return Err(other),
        };
        match tokio::fs::remove_file(self.cache().join(name)).await {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => deleted,
        }
    }

    /// Captures come from the Cloud API, other objects from the local cache.
    pub(crate) async fn list(&self, ext: &str) -> Result<Vec<String>, EngineError> {
        if ext != "cap" {
            return list_dir(self.cache()).await;
        }
        let ids = self.inner.0.list("").await?;
        Ok(ids
            .into_iter()
            .map(|id| format!("{id}.cap"))
            .filter(|n| check_name(n).is_ok())
            .collect())
    }
}

/// The redacted metadata of a capture: method and path without the query, status, error kind,
/// message, and frame. No header, body, call, or key. The redactor masks secret patterns before
/// each cut, so that a cut cannot break a secret out of its pattern.
#[must_use]
pub fn metadata(redactor: &Redactor, capture: &Capture) -> Value {
    let clean = |mut text: String, max: usize| {
        redactor.text(&mut text);
        text.chars().take(max).collect::<String>()
    };
    let (request, outcome) = (&capture.request, &capture.outcome);
    let path = crate::dedup::path_of(&request.target);
    let route = clean(format!("{} {path}", request.method), MAX_TEXT);
    let error = outcome.error.as_ref();
    // A failed assert with no exception is an `assertion` error. Its reason is the message.
    let reason =
        outcome.capture_reason.clone().filter(|_| error.is_none()).map(|r| clean(r, usize::MAX));
    // The message often holds IDs, so it stays out of the fingerprint. Only the reason tells
    // two asserts apart, so its hash is in it.
    let fingerprint = match (error, &reason) {
        (Some(e), _) => format!("{}@{}", e.kind, e.frame.as_deref().unwrap_or(&route)),
        (None, Some(r)) => format!("assertion:{}@{route}", crate::redact::stable_hash(r)),
        (None, None) => format!("{}@{route}", outcome.status),
    };
    let kind = error.map(|e| e.kind.clone()).or(reason.as_ref().map(|_| "assertion".into()));
    let message = error.map(|e| e.message.clone()).or(reason);
    json!({
        "id": capture.id,
        "error_fingerprint": clean(fingerprint, MAX_FINGERPRINT),
        "status": capture.status,
        "service": capture.service,
        "trace_id": capture.trace_id,
        "http_status": outcome.status,
        "route": route,
        "error_kind": kind.map(|k| clean(k, MAX_TEXT)),
        "error_message": message.map(|m| clean(m, MAX_TEXT)),
        "origin": capture.origin,
        "kind": capture.kind,
        "name": capture.name.clone().map(|n| clean(n, usize::MAX)),
    })
}
