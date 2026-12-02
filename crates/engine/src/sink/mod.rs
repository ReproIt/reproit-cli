//! Where captures go: a directory (`.reproit/` when there is no sink), or
//! object storage on S3, Google Cloud Storage, or Azure Blob Storage. The
//! SDK writes through a bounded background uploader. The CLI reads, lists,
//! and deletes through the same `Store`.
//!
//! Layout: `captures/<id>.json` and `triage/<error identity>.json`.

mod azure;
mod gcs;
mod http;
mod s3;
mod upload;

use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};

use reproit_record::config::{Sink, SinkLocation};
use reqwest::{Method, StatusCode};

pub use upload::{SPOOL_RETRY, Uploader};

#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error("sink configuration: {0}")]
    Config(String),
    #[error("local store {0}: {1}")]
    Io(String, #[source] std::io::Error),
    /// The sink, the method, the key, and why. The text never holds a URL
    /// or a secret.
    #[error("{0} request {1} {2} failed: {3}")]
    Request(&'static str, String, String, String),
}

const LIST_PAGES: usize = 1_000;
const NO_CLOUD: &str = "the Cloud sink is not available in this build: use kind = \"s3\", \
                        \"gcs\", \"azure\", or \"dir\", or no [sink]";

/// Names on one list page, and the token of the next page.
type Page = (Vec<String>, Option<String>);
type Opened = Result<Box<dyn Remote>, SinkError>;
type Found = Result<Option<Vec<u8>>, SinkError>;

/// An object store, which only makes requests. Names are full object names.
/// `RemoteStore` checks the status, follows the pages, and applies the
/// limits, the same for each kind.
trait Remote: Send + Sync {
    fn object(&self, method: &Method, name: &str, body: &[u8]) -> http::Response;
    /// One list page of the names that start with `prefix`.
    fn list(&self, prefix: &str, token: Option<&str>) -> http::Response;
    /// `None` when the page is not valid.
    fn parse(&self, page: &[u8]) -> Option<Page>;
}

/// A capture store. `Local` is a directory: the `dir` sink, or `.reproit/`.
pub enum Store {
    Local(PathBuf),
    Remote(RemoteStore),
}

/// An S3, GCS, or Azure store: the kind name, the object prefix, and the
/// requests.
pub struct RemoteStore(&'static str, String, Box<dyn Remote>);

impl Store {
    /// The store from `[sink]`, or the local store under `project_root`.
    pub fn open(sink: Option<&Sink>, project_root: &Path) -> Result<Store, SinkError> {
        match sink.map(|sink| (sink, sink.location())) {
            None => Ok(Store::Local(project_root.join(".reproit"))),
            Some((_, Ok(SinkLocation::Dir(path)))) => Ok(Store::Local(project_root.join(path))),
            Some((sink, Ok(location))) => Store::remote(sink, location, http::process_env()),
            Some((_, Err(error))) => Err(SinkError::Config(error.to_string())),
        }
    }

    fn remote(sink: &Sink, location: SinkLocation, env: http::Env) -> Result<Store, SinkError> {
        let (kind, prefix, remote): (_, _, Box<dyn Remote>) = match location {
            SinkLocation::S3 { bucket, prefix } => ("S3", prefix, s3::open(sink, &bucket, env)?),
            SinkLocation::Gcs { bucket, prefix } => ("GCS", prefix, gcs::open(sink, bucket, env)?),
            SinkLocation::Azure {
                account,
                container,
                prefix,
            } => ("Azure", prefix, azure::open(sink, account, container, env)?),
            SinkLocation::Dir(_) | SinkLocation::Cloud => {
                return Err(SinkError::Config(NO_CLOUD.into()));
            }
        };
        Ok(Store::Remote(RemoteStore(kind, prefix, remote)))
    }

    pub fn put(&self, key: &str, bytes: &[u8]) -> Result<(), SinkError> {
        self.object(&Method::PUT, key, bytes).map(drop)
    }

    pub fn get(&self, key: &str) -> Found {
        self.object(&Method::GET, key, &[])
    }

    pub fn delete(&self, key: &str) -> Result<(), SinkError> {
        self.object(&Method::DELETE, key, &[]).map(drop)
    }

    /// One object request. A missing object gives `None`, also on a delete.
    fn object(&self, method: &Method, key: &str, body: &[u8]) -> Found {
        check_key(key)?;
        let root = match self {
            Store::Local(root) => root,
            Store::Remote(store) => return store.object(method, key, body),
        };
        let path = local_path(root, key);
        let io = |error| SinkError::Io(path.display().to_string(), error);
        let result = match *method {
            Method::GET => std::fs::read(&path),
            Method::PUT => {
                // Write then rename, so a reader never sees a partial capture.
                let partial = path.with_extension("partial");
                (path.parent().map_or(Ok(()), std::fs::create_dir_all))
                    .and_then(|()| std::fs::write(&partial, body))
                    .and_then(|()| std::fs::rename(&partial, &path))
                    .map(|()| Vec::new())
            }
            _ => std::fs::remove_file(&path).map(|()| Vec::new()),
        };
        match result {
            Err(error) if error.kind() == NotFound && *method != Method::PUT => Ok(None),
            result => result.map(Some).map_err(io),
        }
    }

    /// Keys under `prefix` (for example `captures/`), sorted.
    pub fn list(&self, prefix: &str) -> Result<Vec<String>, SinkError> {
        check_key(prefix)?;
        let dir = match self {
            Store::Local(root) => local_path(root, prefix),
            Store::Remote(store) => return store.list(prefix),
        };
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries.filter_map(Result::ok),
            Err(error) if error.kind() == NotFound => return Ok(Vec::new()),
            Err(error) => return Err(SinkError::Io(dir.display().to_string(), error)),
        };
        let names = entries.filter_map(|entry| entry.file_name().into_string().ok());
        let is_json = |ext: &std::ffi::OsStr| ext.eq_ignore_ascii_case("json");
        let json = |name: &String| Path::new(name).extension().is_some_and(is_json);
        let mut keys: Vec<_> = names.filter(json).map(|n| format!("{prefix}{n}")).collect();
        keys.sort();
        Ok(keys)
    }

    /// Writes, reads, lists, and deletes one test object under `check/`, so
    /// a sink problem shows at setup and not after the first bug.
    pub fn check(&self) -> Vec<(&'static str, Result<(), SinkError>)> {
        let mut random = [0_u8; 8];
        let _ = getrandom::fill(&mut random);
        let key = format!("check/{}.json", hex::encode(random));
        let body = format!("{{\"check\":\"{key}\"}}");
        let kind = match self {
            Store::Local(_) => "dir",
            Store::Remote(store) => store.0,
        };
        let fail = |method: &str, reason: &str| {
            Err(SinkError::Request(
                kind,
                method.into(),
                key.clone(),
                reason.into(),
            ))
        };
        let write = self.put(&key, body.as_bytes());
        let read = match self.get(&key) {
            Ok(Some(bytes)) if bytes == body.as_bytes() => Ok(()),
            Ok(Some(_)) => fail("GET", "the object read back is not the object written"),
            Ok(None) => fail("GET", "the object written is missing"),
            Err(error) => Err(error),
        };
        let list = match self.list("check/") {
            Ok(keys) if keys.contains(&key) => Ok(()),
            Ok(_) => fail("LIST", "the list does not hold the object written"),
            Err(error) => Err(error),
        };
        vec![
            ("write", write),
            ("read", read),
            ("list", list),
            ("delete", self.delete(&key)),
        ]
    }
}

impl RemoteStore {
    fn object(&self, method: &Method, key: &str, body: &[u8]) -> Found {
        let result = self.2.object(method, &object_name(&self.1, key), body);
        if *method != Method::PUT && matches!(result, Ok((StatusCode::NOT_FOUND, _))) {
            return Ok(None);
        }
        self.checked(method.as_str(), key, result).map(Some)
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>, SinkError> {
        let (full, strip) = (object_name(&self.1, prefix), object_name(&self.1, ""));
        let (mut keys, mut token) = (Vec::new(), None);
        for _ in 0..LIST_PAGES {
            let page = self.checked("LIST", prefix, self.2.list(&full, token.as_deref()))?;
            let invalid = || self.error("LIST", prefix, "the list response is not valid".into());
            let (names, next) = self.2.parse(&page).ok_or_else(invalid)?;
            let relative = names.iter().filter_map(|name| name.strip_prefix(&strip));
            keys.extend(relative.map(Into::into));
            token = next;
            if token.is_none() {
                keys.sort();
                return Ok(keys);
            }
        }
        Err(self.error("LIST", prefix, format!("more than {LIST_PAGES} pages")))
    }

    /// The body of a response with a success status, or an error with the
    /// status and the start of the body.
    fn checked(&self, method: &str, key: &str, sent: http::Response) -> Result<Vec<u8>, SinkError> {
        let (status, body) = sent.map_err(|reason| self.error(method, key, reason))?;
        if !status.is_success() {
            let text: String = String::from_utf8_lossy(&body).chars().take(300).collect();
            return Err(self.error(method, key, format!("status {status}: {text}")));
        }
        Ok(body)
    }

    fn error(&self, method: &str, key: &str, reason: String) -> SinkError {
        SinkError::Request(self.0, method.into(), key.into(), reason)
    }
}

/// A key has segments that are not empty, `.`, or `..`, so it cannot leave
/// the store root or the object prefix.
fn check_key(key: &str) -> Result<(), SinkError> {
    let safe = |part: &str| !part.is_empty() && part != "." && part != "..";
    let invalid = || SinkError::Config(format!("invalid store key {key:?}"));
    let valid = key.trim_end_matches('/').split('/').all(safe);
    valid.then_some(()).ok_or_else(invalid)
}

/// The path of a key that `check_key` accepted.
fn local_path(root: &Path, key: &str) -> PathBuf {
    let parts = key.trim_end_matches('/').split('/');
    parts.fold(root.to_path_buf(), |path, part| path.join(part))
}

/// The object name of `key` under the store prefix. The prefix has no `/`
/// at either end, and a checked key does not start with one.
fn object_name(prefix: &str, key: &str) -> String {
    format!("{prefix}/{key}").trim_start_matches('/').to_owned()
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
    fn check_writes_reads_lists_and_deletes_one_object() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let steps = store.check();
        let names: Vec<_> = steps.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["write", "read", "list", "delete"]);
        assert!(steps.iter().all(|(_, result)| result.is_ok()), "{steps:?}");
        assert_eq!(store.list("check/").unwrap(), [] as [String; 0]);
        // A store that cannot be written fails each step that needs the object.
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let steps = Store::Local(file).check();
        // Windows reports the missing object on delete, which is not an error.
        assert!(
            steps[..3].iter().all(|(_, result)| result.is_err()),
            "{steps:?}"
        );
    }
}
