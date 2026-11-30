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

use std::path::{Path, PathBuf};

use reproit_record::config::{Sink, SinkLocation};
use reqwest::{Method, StatusCode};

pub use azure::AzureStore;
pub use gcs::GcsStore;
pub use s3::S3Store;
pub use upload::Uploader;

#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error("sink configuration: {0}")]
    Config(String),
    #[error("local store {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("{sink} request {method} {key} failed: {reason}")]
    Request {
        sink: &'static str,
        method: String,
        key: String,
        reason: String,
    },
    /// The text never holds a secret.
    #[error("credentials: {0}")]
    Credentials(String),
}

const LIST_PAGES: usize = 1_000;

/// Keys on one list page, and the token of the next page.
type Page = (Vec<String>, Option<String>);

/// An object store. It only makes requests: `Store` checks the status,
/// follows the pages, and applies the limits, the same for each kind.
trait Remote {
    fn sink(&self) -> &'static str;
    /// One request for the object `key`, relative to the store prefix.
    fn object(&self, method: &Method, key: &str, body: &[u8]) -> http::Response;
    /// Keys under `prefix`, relative to the store prefix.
    fn page(&self, prefix: &str, token: Option<&str>) -> Result<Page, SinkError>;
}

/// A capture store. `Local` is a directory: the `dir` sink, or `.reproit/`.
pub enum Store {
    Local(PathBuf),
    S3(S3Store),
    Gcs(GcsStore),
    Azure(AzureStore),
}

impl Store {
    /// The store from `[sink]`, or the local store under `project_root`.
    pub fn open(sink: Option<&Sink>, project_root: &Path) -> Result<Store, SinkError> {
        let Some(sink) = sink else {
            return Ok(Store::Local(project_root.join(".reproit")));
        };
        let location = sink
            .location()
            .map_err(|error| SinkError::Config(error.to_string()))?;
        let env = http::process_env();
        match location {
            SinkLocation::S3 { .. } => S3Store::from_config(sink, env).map(Store::S3),
            SinkLocation::Gcs { .. } => GcsStore::from_config(sink, env).map(Store::Gcs),
            SinkLocation::Azure { .. } => AzureStore::from_config(sink, env).map(Store::Azure),
            SinkLocation::Dir(path) => Ok(Store::Local(project_root.join(path))),
            SinkLocation::Cloud => Err(SinkError::Config(
                "the Cloud sink is not available in this build: use kind = \"s3\", \"gcs\", \
                 \"azure\", or \"dir\", or no [sink]"
                    .into(),
            )),
        }
    }

    fn remote(&self) -> Result<&dyn Remote, &Path> {
        match self {
            Store::Local(root) => Err(root),
            Store::S3(store) => Ok(store),
            Store::Gcs(store) => Ok(store),
            Store::Azure(store) => Ok(store),
        }
    }

    /// Sends one object request. A missing object gives `None`.
    fn request(
        remote: &dyn Remote,
        method: &Method,
        key: &str,
        body: &[u8],
    ) -> Result<Option<Vec<u8>>, SinkError> {
        let result = remote.object(method, key, body);
        if *method != Method::PUT && matches!(result, Ok((StatusCode::NOT_FOUND, _))) {
            return Ok(None);
        }
        http::checked(remote.sink(), method.as_str(), key, result).map(Some)
    }

    pub fn put(&self, key: &str, bytes: &[u8]) -> Result<(), SinkError> {
        check_key(key)?;
        match self.remote() {
            Ok(remote) => Store::request(remote, &Method::PUT, key, bytes).map(drop),
            Err(root) => {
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
        }
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, SinkError> {
        check_key(key)?;
        match self.remote() {
            Ok(remote) => Store::request(remote, &Method::GET, key, &[]),
            Err(root) => {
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
        }
    }

    /// Keys under `prefix` (for example `captures/`), sorted.
    pub fn list(&self, prefix: &str) -> Result<Vec<String>, SinkError> {
        check_key(prefix)?;
        let mut keys = match self.remote() {
            Ok(remote) => list_remote(remote, prefix)?,
            Err(root) => {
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
        };
        keys.sort();
        Ok(keys)
    }

    pub fn delete(&self, key: &str) -> Result<(), SinkError> {
        check_key(key)?;
        match self.remote() {
            Ok(remote) => Store::request(remote, &Method::DELETE, key, &[]).map(drop),
            Err(root) => {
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
        }
    }
}

fn list_remote(remote: &dyn Remote, prefix: &str) -> Result<Vec<String>, SinkError> {
    let mut keys = Vec::new();
    let mut token = None;
    for _ in 0..LIST_PAGES {
        let (page, next) = remote.page(prefix, token.as_deref())?;
        keys.extend(page);
        token = next;
        if token.is_none() {
            return Ok(keys);
        }
    }
    Err(SinkError::Request {
        sink: remote.sink(),
        method: "LIST".into(),
        key: prefix.to_owned(),
        reason: format!("more than {LIST_PAGES} pages"),
    })
}

/// A key has segments that are not empty, `.`, or `..`, so it cannot leave
/// the store root or the object prefix.
fn check_key(key: &str) -> Result<(), SinkError> {
    let safe = |part: &str| !part.is_empty() && part != "." && part != "..";
    if key.trim_end_matches('/').split('/').all(safe) {
        Ok(())
    } else {
        Err(SinkError::Config(format!("invalid store key {key:?}")))
    }
}

fn local_path(root: &Path, key: &str) -> Result<PathBuf, SinkError> {
    check_key(key)?;
    Ok(key
        .trim_end_matches('/')
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part)))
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
}
