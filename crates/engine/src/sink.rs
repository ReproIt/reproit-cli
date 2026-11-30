//! Where captures go: the local store (`.reproit/`) or S3-compatible object
//! storage. The SDK writes through a bounded background uploader. The CLI
//! reads, lists, and deletes through the same `Store`.
//!
//! Layout: `captures/<id>.json` and `triage/<error identity>.json`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, SystemTime};

use aws_sigv4::http_request::{
    PayloadChecksumKind, SignableBody, SignableRequest, SigningSettings, sign,
};
use aws_sigv4::sign::v4;
use reproit_record::config::{Sink, SinkKind};
use reproit_record::limits::{UPLOAD_BYTES, UPLOAD_CAPTURES, UPLOAD_RETRIES};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_PAGES: usize = 1_000;
const RETRY_BASE: Duration = Duration::from_millis(200);

#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error("sink configuration: {0}")]
    Config(String),
    #[error("local store {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("S3 request {method} {key} failed: {reason}")]
    S3 {
        method: &'static str,
        key: String,
        reason: String,
    },
}

/// A capture store.
pub enum Store {
    Local(PathBuf),
    S3(S3Store),
}

impl Store {
    /// The store from `[sink]`, or the local store under `project_root`.
    pub fn open(sink: Option<&Sink>, project_root: &Path) -> Result<Store, SinkError> {
        match sink {
            None => Ok(Store::Local(project_root.join(".reproit"))),
            Some(sink) if sink.kind == SinkKind::S3 => S3Store::from_config(sink).map(Store::S3),
            Some(_) => Err(SinkError::Config(
                "the Cloud sink is not available in this build: use kind = \"s3\" or no [sink]"
                    .into(),
            )),
        }
    }

    pub fn put(&self, key: &str, bytes: &[u8]) -> Result<(), SinkError> {
        match self {
            Store::Local(root) => {
                let path = local_path(root, key)?;
                let io = |source| SinkError::Io {
                    path: path.display().to_string(),
                    source,
                };
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(io)?;
                }
                // Write then rename, so a reader never sees a partial capture.
                let partial = path.with_extension("partial");
                std::fs::write(&partial, bytes).map_err(io)?;
                std::fs::rename(&partial, &path).map_err(io)
            }
            Store::S3(store) => store.request("PUT", key, bytes).map(drop),
        }
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, SinkError> {
        match self {
            Store::Local(root) => {
                let path = local_path(root, key)?;
                match std::fs::read(&path) {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(source) => Err(SinkError::Io {
                        path: path.display().to_string(),
                        source,
                    }),
                }
            }
            Store::S3(store) => store.get(key),
        }
    }

    /// Keys under `prefix` (for example `captures/`), sorted.
    pub fn list(&self, prefix: &str) -> Result<Vec<String>, SinkError> {
        let mut keys = match self {
            Store::Local(root) => {
                let dir = local_path(root, prefix)?;
                match std::fs::read_dir(&dir) {
                    Ok(entries) => entries
                        .filter_map(Result::ok)
                        .filter_map(|entry| entry.file_name().into_string().ok())
                        .filter(|name| {
                            Path::new(name)
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                        })
                        .map(|name| format!("{prefix}{name}"))
                        .collect(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(source) => {
                        return Err(SinkError::Io {
                            path: dir.display().to_string(),
                            source,
                        });
                    }
                }
            }
            Store::S3(store) => store.list(prefix)?,
        };
        keys.sort();
        Ok(keys)
    }

    pub fn delete(&self, key: &str) -> Result<(), SinkError> {
        match self {
            Store::Local(root) => {
                let path = local_path(root, key)?;
                match std::fs::remove_file(&path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        Err(SinkError::Io {
                            path: path.display().to_string(),
                            source: error,
                        })
                    }
                    _ => Ok(()),
                }
            }
            Store::S3(store) => store.request("DELETE", key, &[]).map(drop),
        }
    }
}

fn local_path(root: &Path, key: &str) -> Result<PathBuf, SinkError> {
    let safe = |part: &str| !part.is_empty() && part != "." && part != "..";
    let parts: Vec<&str> = key.trim_end_matches('/').split('/').collect();
    if !parts.iter().all(|part| safe(part)) {
        return Err(SinkError::Config(format!("invalid store key {key:?}")));
    }
    Ok(parts
        .iter()
        .fold(root.to_path_buf(), |path, part| path.join(part)))
}

/// An S3-compatible bucket. Requests use path-style URLs and `SigV4` header
/// signing. Credentials come from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
/// and the optional `AWS_SESSION_TOKEN`.
pub struct S3Store {
    endpoint: String,
    bucket: String,
    prefix: String,
    region: String,
    credentials: aws_credential_types::Credentials,
    /// Made on first use: a blocking client must not be made or dropped on
    /// an async runtime thread, and the SDK opens the store during startup.
    client: std::sync::OnceLock<Result<reqwest::blocking::Client, String>>,
}

impl S3Store {
    fn from_config(sink: &Sink) -> Result<S3Store, SinkError> {
        let (bucket, prefix) = sink
            .s3_location()
            .map_err(|error| SinkError::Config(error.to_string()))?;
        let region = sink.region.clone().unwrap_or_else(|| "us-east-1".into());
        let endpoint = sink
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let (Some(access), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY"))
        else {
            return Err(SinkError::Config(
                "S3 sink needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY".into(),
            ));
        };
        let credentials = aws_credential_types::Credentials::new(
            access,
            secret,
            env("AWS_SESSION_TOKEN"),
            None,
            "reproit",
        );
        Ok(S3Store {
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            bucket,
            prefix,
            region,
            credentials,
            client: std::sync::OnceLock::new(),
        })
    }

    fn object_url(&self, key: &str) -> String {
        let key = if self.prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{}/{key}", self.prefix)
        };
        format!("{}/{}/{key}", self.endpoint, self.bucket)
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, SinkError> {
        let url = self.object_url(key);
        let response = self.send("GET", &url, &[], key)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::checked("GET", key, response).map(Some)
    }

    fn request(&self, method: &'static str, key: &str, body: &[u8]) -> Result<Vec<u8>, SinkError> {
        let url = self.object_url(key);
        let response = self.send(method, &url, body, key)?;
        Self::checked(method, key, response)
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>, SinkError> {
        let full_prefix = if self.prefix.is_empty() {
            prefix.to_owned()
        } else {
            format!("{}/{prefix}", self.prefix)
        };
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..LIST_PAGES {
            let mut url = format!(
                "{}/{}?list-type=2&prefix={}",
                self.endpoint,
                self.bucket,
                percent_encode(&full_prefix)
            );
            if let Some(token) = &token {
                url = format!("{url}&continuation-token={}", percent_encode(token));
            }
            let response = self.send("GET", &url, &[], prefix)?;
            let xml =
                String::from_utf8_lossy(&Self::checked("LIST", prefix, response)?).into_owned();
            let strip = self.prefix.len() + usize::from(!self.prefix.is_empty());
            keys.extend(
                xml_values(&xml, "Key")
                    .into_iter()
                    .map(|key| key.get(strip..).unwrap_or_default().to_owned()),
            );
            token = xml_values(&xml, "NextContinuationToken")
                .first()
                .map(|value| (*value).to_owned());
            if token.is_none() {
                return Ok(keys);
            }
        }
        Err(SinkError::S3 {
            method: "LIST",
            key: prefix.to_owned(),
            reason: format!("more than {LIST_PAGES} pages"),
        })
    }

    fn send(
        &self,
        method: &'static str,
        url: &str,
        body: &[u8],
        key: &str,
    ) -> Result<reqwest::blocking::Response, SinkError> {
        let error = |reason: String| SinkError::S3 {
            method,
            key: key.to_owned(),
            reason,
        };
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        let identity = self.credentials.clone().into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|e| error(e.to_string()))?
            .into();
        let signable =
            SignableRequest::new(method, url, std::iter::empty(), SignableBody::Bytes(body))
                .map_err(|e| error(e.to_string()))?;
        let (instructions, _) = sign(signable, &params)
            .map_err(|e| error(e.to_string()))?
            .into_parts();
        let method =
            reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| error(e.to_string()))?;
        let client = self
            .client
            .get_or_init(|| {
                reqwest::blocking::Client::builder()
                    .timeout(REQUEST_TIMEOUT)
                    .build()
                    .map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(|e| error(e.clone()))?;
        let mut request = client.request(method, url).body(body.to_vec());
        for (name, value) in instructions.headers() {
            request = request.header(name, value);
        }
        request.send().map_err(|e| error(e.to_string()))
    }

    fn checked(
        method: &'static str,
        key: &str,
        response: reqwest::blocking::Response,
    ) -> Result<Vec<u8>, SinkError> {
        let status = response.status();
        let bytes = response.bytes().map_err(|e| SinkError::S3 {
            method,
            key: key.to_owned(),
            reason: e.to_string(),
        })?;
        if !status.is_success() {
            let text: String = String::from_utf8_lossy(&bytes).chars().take(300).collect();
            return Err(SinkError::S3 {
                method,
                key: key.to_owned(),
                reason: format!("status {status}: {text}"),
            });
        }
        Ok(bytes.to_vec())
    }
}

fn xml_values<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(open.as_str())
        .skip(1)
        .filter_map(|part| part.split_once(close.as_str()).map(|(value, _)| value))
        .collect()
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Sends captures to a store from a background thread. The queue is bounded
/// by count and bytes. A full queue or a failed upload drops the capture and
/// counts it, so the app never waits.
pub struct Uploader {
    sender: SyncSender<(String, Vec<u8>)>,
    queued_bytes: Arc<AtomicUsize>,
    dropped: Arc<AtomicU64>,
    uploaded: Arc<AtomicU64>,
}

impl Uploader {
    pub fn start(store: Store, panic_in_thread: bool) -> Uploader {
        let (sender, receiver) = sync_channel(UPLOAD_CAPTURES);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let uploaded = Arc::new(AtomicU64::new(0));
        let worker = Worker {
            store,
            receiver,
            queued_bytes: Arc::clone(&queued_bytes),
            dropped: Arc::clone(&dropped),
            uploaded: Arc::clone(&uploaded),
            panic_in_thread,
        };
        let spawned = std::thread::Builder::new()
            .name("reproit-upload".into())
            .spawn(move || worker.run());
        if spawned.is_err() {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
        Uploader {
            sender,
            queued_bytes,
            dropped,
            uploaded,
        }
    }

    /// Queues one capture. Returns false when it was dropped.
    pub fn submit(&self, key: String, bytes: Vec<u8>) -> bool {
        let size = bytes.len();
        let previous = self.queued_bytes.fetch_add(size, Ordering::SeqCst);
        if previous + size > UPLOAD_BYTES {
            self.queued_bytes.fetch_sub(size, Ordering::SeqCst);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        match self.sender.try_send((key, bytes)) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.queued_bytes.fetch_sub(size, Ordering::SeqCst);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn uploaded(&self) -> u64 {
        self.uploaded.load(Ordering::Relaxed)
    }
}

struct Worker {
    store: Store,
    receiver: Receiver<(String, Vec<u8>)>,
    queued_bytes: Arc<AtomicUsize>,
    dropped: Arc<AtomicU64>,
    uploaded: Arc<AtomicU64>,
    panic_in_thread: bool,
}

impl Worker {
    fn run(self) {
        while let Ok((key, bytes)) = self.receiver.recv() {
            assert!(!self.panic_in_thread, "injected fault: sink");
            let mut delay = RETRY_BASE;
            let mut sent = false;
            for attempt in 0..=UPLOAD_RETRIES {
                if attempt > 0 {
                    std::thread::sleep(delay);
                    delay *= 2;
                }
                if self.store.put(&key, &bytes).is_ok() {
                    sent = true;
                    break;
                }
            }
            self.queued_bytes.fetch_sub(bytes.len(), Ordering::SeqCst);
            let counter = if sent { &self.uploaded } else { &self.dropped };
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_store_round_trips_and_rejects_escaping_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        store.put("captures/a.json", b"{}").unwrap();
        assert_eq!(store.get("captures/a.json").unwrap(), Some(b"{}".to_vec()));
        assert_eq!(store.list("captures/").unwrap(), ["captures/a.json"]);
        store.delete("captures/a.json").unwrap();
        assert_eq!(store.get("captures/a.json").unwrap(), None);
        assert!(store.put("../x.json", b"{}").is_err());
        assert!(store.put("captures/../../x.json", b"{}").is_err());
    }

    #[test]
    fn uploader_writes_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = Uploader::start(Store::Local(dir.path().to_path_buf()), false);
        assert!(uploader.submit("captures/b.json".into(), b"{}".to_vec()));
        for _ in 0..200 {
            if uploader.uploaded() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(uploader.uploaded(), 1);
        assert!(dir.path().join("captures/b.json").exists());
    }

    #[test]
    fn uploader_drops_above_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let uploader = Uploader::start(Store::Local(dir.path().to_path_buf()), false);
        assert!(!uploader.submit("captures/big.json".into(), vec![0; UPLOAD_BYTES + 1]));
        assert_eq!(uploader.dropped(), 1);
    }

    #[test]
    fn xml_keys_are_extracted() {
        let xml = "<a><Key>p/captures/1.json</Key><Key>p/captures/2.json</Key></a>";
        assert_eq!(xml_values(xml, "Key").len(), 2);
    }
}
