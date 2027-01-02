//! Repro It Cloud: sealed blobs go straight to the org bucket through presigned URLs, and the
//! Cloud API gets only redacted metadata. The capture key never leaves this process. Read blobs
//! are cached in a local folder, so a second replay needs no network.

use std::path::PathBuf;
use std::time::Duration;

use reproit_capsule::{Cipher, Redactor, metadata};
use reproit_record::{Capture, CaptureId, TraceId};
use reqwest::Method;
use serde_json::{Value, json};

use crate::EngineError;
use crate::error::{refusal, root_cause, transport_text};
use crate::quota::MAX_FLUSHES;
use crate::s3::read_bounded;
use crate::sink::{check_name, list_dir, local};
use crate::store::open_capture;

/// The most results that the Cloud API takes in one check report.
const MAX_REPORT: usize = 1_000;
/// The largest JSON reply the client reads from the Cloud API.
const MAX_API_BYTES: usize = 8 * 1024 * 1024;
/// A dot file in the cache that marks a capture whose upload has not succeeded. It starts with a
/// dot, so `check_name`, `list`, and `prune` never see it.
const PENDING_PREFIX: &str = ".pending-";
/// The most pending uploads that one retry takes, so that a long outage cannot make it endless.
const MAX_RETRIES: usize = 1_000;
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
    /// The variable that holds the key, to name it when Cloud refuses it.
    key_env: String,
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
            .map_err(transport_text);
        let url = url.trim_end_matches('/').to_owned();
        Self { url, api_key, key_env: "REPROIT_API_KEY".to_owned(), client }
    }

    /// The variable of `[sink] api_key_env`, when it is not `REPROIT_API_KEY`.
    #[must_use]
    pub fn with_key_env(mut self, name: &str) -> Self {
        name.clone_into(&mut self.key_env);
        self
    }

    /// Names the host only: a URL can hold userinfo, and a path can hold a query.
    fn unreachable(&self, err: &reqwest::Error) -> EngineError {
        let url = reqwest::Url::parse(&self.url).ok();
        let host = url.as_ref().and_then(|u| {
            let port = u.port().map_or(String::new(), |port| format!(":{port}"));
            u.host_str().map(|host| format!("{host}{port}"))
        });
        let host = host.unwrap_or_else(|| "Repro It Cloud".to_owned());
        let cause = root_cause(err).unwrap_or_else(|| "the request failed".to_owned());
        EngineError::Unreachable { host, cause }
    }

    fn client(&self) -> Result<&reqwest::Client, EngineError> {
        self.client.as_ref().map_err(|e| EngineError::Transport(e.clone()))
    }

    /// Calls the Cloud API and returns the JSON reply. A `timeout` replaces the one of the
    /// client.
    async fn api(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, EngineError> {
        let mut request = self.client()?.request(method.clone(), format!("{}{path}", self.url));
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        request = request.bearer_auth(&self.api_key);
        if let Some(body) = body {
            request = request.header("content-type", "application/json").body(body.to_string());
        }
        let response = request.send().await.map_err(|err| self.unreachable(&err))?;
        let status = response.status().as_u16();
        let bytes = match read_bounded(response, MAX_API_BYTES).await {
            // The status is the refusal. A body that is cut or too large must not turn it into
            // an outage, which `reproit check` only warns about.
            Err(_) if matches!(status, 401..=403) => Vec::new(),
            read => read?,
        };
        let message = || String::from_utf8_lossy(&bytes).chars().take(300).collect::<String>();
        match status {
            200..=299 => Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null)),
            404 => Err(EngineError::NoRoute(path.to_owned())),
            401..=403 => {
                let cloud = (self.url.as_str(), self.key_env.as_str());
                let text = refusal(status, &method, path, &message(), cloud).unwrap_or_else(|| {
                    EngineError::Cloud { status, message: message() }.to_string()
                });
                Err(EngineError::Refused { status, text })
            }
            _ => Err(EngineError::Cloud { status, message: message() }),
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
        let response = request.send().await?;
        let status = response.status().as_u16();
        let bytes = read_bounded(response, crate::s3::MAX_RESPONSE_BYTES).await?;
        if !(200..300).contains(&status) {
            let message = String::from_utf8_lossy(&bytes).chars().take(300).collect();
            return Err(EngineError::S3 { status, message });
        }
        Ok(bytes)
    }

    /// Uploads the sealed blob, then posts the redacted metadata. A 409 on either call means
    /// that Cloud has the capture, so there is nothing left to send.
    async fn upload(&self, meta: &Value, sealed: Vec<u8>) -> Result<(), EngineError> {
        // Cloud signs the size into the URL, so the bucket takes no other body.
        let body = json!({"id": meta["id"], "size": sealed.len()});
        let reply = self.api(Method::POST, "/v1/captures/upload-url", Some(&body), None).await;
        if let Err(EngineError::Cloud { status: 409, .. }) = reply {
            return Ok(());
        }
        self.transfer(Some(sealed), &Self::presigned(&reply?)?).await?;
        match self.api(Method::POST, "/v1/captures", Some(meta), None).await {
            Ok(_) | Err(EngineError::Cloud { status: 409, .. }) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// The capture IDs of a `/v1/captures` list, in its order (the Cloud API returns at most 200).
    async fn list(&self, path: &str) -> Result<Vec<String>, EngineError> {
        let rows = self.api(Method::GET, &format!("/v1/captures{path}"), None, None).await?;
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

    /// The success baseline of the org (of `service` only, when given): at most `limit` capture
    /// IDs, the newest of each route first. Each blob downloads on first load into the local
    /// cache and opens only with the local key.
    ///
    /// # Errors
    /// `service` is not a service name, the request fails, or the Cloud API refuses it.
    pub async fn baseline(
        &self,
        service: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CaptureId>, EngineError> {
        let service = service.unwrap_or_default();
        // The name goes into the query as it is, so only URL-safe names pass.
        if !service.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) {
            return Err(EngineError::Transport(format!("{service:?} is not a service name")));
        }
        let ids = self.list(&format!("/baseline?limit={limit}&service={service}")).await?;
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
        let reply = self.api(Method::GET, &path, None, timeout).await?;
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
        let reply = self.api(Method::PATCH, &path, Some(&json!({"name": name})), None).await;
        reply.map(drop).map_err(|err| missing(err, id.as_str()))
    }

    async fn download(&self, id: &str) -> Result<Vec<u8>, EngineError> {
        let path = format!("/v1/captures/{id}/download-url");
        let reply = self.api(Method::GET, &path, None, None).await?;
        self.transfer(None, &Self::presigned(&reply)?).await
    }

    /// Posts the results of `reproit check` for one commit, in batches that the Cloud API takes.
    /// Cloud marks the captures kept, unless they are the `baseline` (`--from-cloud`), which
    /// must stay under its rolling cap.
    ///
    /// # Errors
    /// The request fails or the Cloud API refuses it.
    pub async fn report(
        &self,
        commit: &str,
        branch: &str,
        results: &[CheckReport],
        baseline: bool,
    ) -> Result<(), EngineError> {
        let results: Vec<Value> = results
            .iter()
            .map(|r| {
                let result = if r.pass { "pass" } else { "regression" };
                json!({"id": r.id, "kind": r.kind, "result": result})
            })
            .collect();
        for batch in results.chunks(MAX_REPORT) {
            let mut body = json!({"commit": commit, "branch": branch, "results": batch});
            // Only sent when set, so that an older Cloud server still takes the report.
            if baseline {
                body["baseline"] = json!(true);
            }
            self.api(Method::POST, "/v1/checks/report", Some(&body), None).await?;
        }
        Ok(())
    }
}

/// A 404 on the path of one capture means that Cloud does not hold it.
fn missing(err: EngineError, id: &str) -> EngineError {
    match err {
        EngineError::NoRoute(_) => EngineError::NotFound(id.to_owned()),
        other => other,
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
        self.keep_pending(&capture.id, &sealed).await?;
        self.inner.0.upload(&metadata(&self.inner.2, capture), sealed).await?;
        self.clear_pending(&capture.id).await
    }

    /// Caches the sealed blob and marks it for upload. The blob goes first, so that a retry that
    /// runs at the same time never sees a marker with no blob and drops it.
    pub(crate) async fn keep_pending(
        &self,
        id: &CaptureId,
        sealed: &[u8],
    ) -> Result<(), EngineError> {
        crate::sink::write_atomic(self.cache(), &format!("{id}.cap"), sealed).await?;
        // The marker is empty, so a plain write is enough. `write_atomic` refuses dot names.
        tokio::fs::write(self.marker(id), b"").await?;
        Ok(())
    }

    fn marker(&self, id: &CaptureId) -> PathBuf {
        self.cache().join(format!("{PENDING_PREFIX}{id}"))
    }

    async fn clear_pending(&self, id: &CaptureId) -> Result<(), EngineError> {
        match tokio::fs::remove_file(self.marker(id)).await {
            // Another upload of the same capture can remove it first.
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    /// See [`crate::Store::retry_uploads`].
    pub(crate) async fn retry_uploads(&self, cipher: &Cipher) -> Result<usize, EngineError> {
        let names = list_dir(self.cache()).await?;
        let mut ids: Vec<CaptureId> = names
            .iter()
            .filter_map(|n| n.strip_prefix(PENDING_PREFIX))
            .filter_map(|id| CaptureId::try_from(id.to_owned()).ok())
            .collect();
        ids.sort();
        let mut uploaded = 0;
        for id in ids.into_iter().take(MAX_RETRIES) {
            // Read the cache only: `get` would download a missing blob from Cloud.
            let name = format!("{id}.cap");
            let sealed = match local(&name, tokio::fs::read(self.cache().join(&name)).await) {
                Ok(sealed) => sealed,
                // The quota or `remove` took the blob, so there is nothing left to upload.
                Err(EngineError::NotFound(_)) => {
                    self.clear_pending(&id).await?;
                    continue;
                }
                Err(err) => return Err(err),
            };
            // A blob of another key stays: a run with that key can still upload it.
            let Ok(plain) = cipher.open(&sealed) else { continue };
            let Ok(capture) = Capture::from_json(&plain) else { continue };
            match self.inner.0.upload(&metadata(&self.inner.2, &capture), sealed).await {
                Ok(()) => {
                    self.clear_pending(&id).await?;
                    uploaded += 1;
                }
                // Cloud refused this one capture. The others can still go.
                Err(
                    EngineError::NoRoute(_) | EngineError::Cloud { status: 400 | 413 | 422, .. },
                ) => {}
                // An outage, a bad key, or a rate limit would fail them all, so stop here.
                Err(err) => return Err(err),
            }
        }
        Ok(uploaded)
    }

    /// Other objects (record stats) stay in the local cache only.
    pub(crate) async fn put(&self, name: &str, bytes: &[u8]) -> Result<(), EngineError> {
        crate::sink::write_atomic(self.cache(), name, bytes).await
    }

    /// An object of the local cache. Captures are downloaded by [`Self::load`] only.
    pub(crate) async fn get(&self, name: &str) -> Result<Vec<u8>, EngineError> {
        local(name, tokio::fs::read(self.cache().join(name)).await)
    }

    /// The capture from the cache, else from Cloud. A download enters the cache only when it
    /// opens as this capture, so one bad blob cannot stay there. A cached blob that does not
    /// open counts as a miss, and stays when Cloud has nothing better.
    pub(crate) async fn load(
        &self,
        id: &CaptureId,
        cipher: &Cipher,
    ) -> Result<Capture, EngineError> {
        let name = format!("{id}.cap");
        let cached = match self.get(&name).await {
            Ok(sealed) => Some(open_capture(cipher, &sealed, id)),
            Err(EngineError::NotFound(_)) => None,
            Err(err) => return Err(err),
        };
        if let Some(Ok(capture)) = cached {
            return Ok(capture);
        }
        let fresh = async {
            let sealed = self.inner.0.download(id.as_str()).await;
            let sealed = sealed.map_err(|err| missing(err, id.as_str()))?;
            let capture = open_capture(cipher, &sealed, id)?;
            crate::sink::write_atomic(self.cache(), &name, &sealed).await?;
            Ok(capture)
        };
        match (fresh.await, cached) {
            (Err(_), Some(cached)) => cached,
            (fresh, _) => fresh,
        }
    }

    /// Deletes the capture in Repro It Cloud (row and blob), then in the local cache. When
    /// Cloud cannot be reached, the cached copy stays.
    pub(crate) async fn delete(&self, name: &str) -> Result<(), EngineError> {
        let id = name.strip_suffix(".cap").ok_or_else(|| EngineError::NotFound(name.to_owned()))?;
        let path = format!("/v1/captures/{id}");
        let deleted = match self.inner.0.api(Method::DELETE, &path, None, None).await {
            Ok(_) => Ok(()),
            Err(EngineError::NoRoute(_)) => Err(EngineError::NotFound(id.to_owned())),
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
