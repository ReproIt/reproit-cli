//! Where captures go: the local store (`.reproit/`) or S3-compatible object
//! storage. The SDK writes through a bounded background uploader. The CLI
//! reads, lists, and deletes through the same `Store`.
//!
//! Layout: `captures/<id>.json` and `triage/<error identity>.json`.

mod s3;
mod upload;

use std::path::{Path, PathBuf};

use reproit_record::config::{Sink, SinkKind};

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
