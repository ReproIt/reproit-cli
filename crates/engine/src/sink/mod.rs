//! Where captures go: a directory (`.reproit/` when there is no sink), or
//! object storage on S3, Google Cloud Storage, or Azure Blob Storage. The
//! SDK writes through a bounded background uploader. The CLI reads, lists,
//! and deletes through the same `Store`.

mod azure;
mod gcs;
mod http;
mod s3;
pub mod seal;
mod upload;

use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use reproit_record::config::{Sink, SinkLocation};
use reproit_record::limits::INDEX_FOLDERS;
use reqwest::{Method, StatusCode};
use serde_json::Value;

use self::http::Response;
pub use upload::{SPOOL_RETRY, Uploader, subject_key};

#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error("sink configuration: {0}")]
    Config(String),
    #[error("local store {0}: {1}")]
    Io(String, #[source] std::io::Error),
    /// The kind, the method, the object URL, why, and a hint that starts
    /// with a space. The URL has no query, so the text holds no secret.
    #[error("{0} {1} {2}: {3}.{4}")]
    Request(&'static str, String, String, String, String),
    #[error("{0}")]
    Failed(String),
}

/// The result of each step of `Store::check`.
pub type Checked = Vec<(&'static str, Result<(), SinkError>)>;

const LIST_PAGES: usize = 1_000;
const NO_CLOUD: &str = "the Cloud sink is not available in this build: use an s3://, gs://, \
                        azure://, or dir:// url, a path, or no [sink]";

/// Names on one list page, and the token of the next page.
type Page = (Vec<String>, Option<String>);
type Opened = Result<(Box<dyn Remote>, http::Endpoint), SinkError>;
type Found = Result<Option<Vec<u8>>, SinkError>;

/// An object store that only makes requests, with full object names.
/// `RemoteStore` checks the status, follows pages, and applies the limits.
trait Remote: Send + Sync {
    fn object(&self, method: &Method, name: &str, body: &[u8]) -> http::Response;
    fn list(&self, prefix: &str, token: Option<&str>) -> http::Response;
    /// `None` when the page is not valid.
    fn parse(&self, page: &[u8]) -> Option<Page>;
    /// Reads (`None`) or replaces the bucket lifecycle rules. `None` when
    /// data credentials cannot set them: an Azure policy is an ARM call.
    fn lifecycle(&self, _rules: Option<&Value>) -> Option<http::Response> {
        None
    }
    /// True when `current` holds a rule that `rules` does not replace.
    fn foreign_rules(&self, _current: &[u8], _rules: &Value) -> bool {
        true
    }
}

/// A capture store. `Local` is a directory: the `dir` sink, or `.reproit/`.
pub enum Store {
    Local(PathBuf),
    Remote(RemoteStore),
}

pub struct RemoteStore {
    kind: &'static str,
    prefix: String,
    remote: Box<dyn Remote>,
    /// The bucket URL, and the setting the endpoint came from.
    target: http::Endpoint,
}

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
        let (kind, prefix, (remote, target)) = match location {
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
        let store = RemoteStore {
            kind,
            prefix,
            remote,
            target,
        };
        Ok(Store::Remote(store))
    }

    /// The kind and location, for a log line.
    pub fn describe(&self) -> String {
        match self {
            Store::Local(root) => format!("dir {}", root.display()),
            Store::Remote(store) => format!("{} {}", store.kind, store.target.0),
        }
    }

    /// Writes, reads, lists, and deletes one test object under `check/`.
    /// After a failed write, the other steps do not run.
    pub fn check(&self) -> Checked {
        let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos();
        let key = format!("check/{now}-{}.json", std::process::id());
        let body = format!("{{\"check\":{now}}}");
        let failed = |what: &str| Err(SinkError::Failed(format!("{}: {what}", self.describe())));
        let steps = ["write", "read", "list", "delete"].into_iter();
        let write = self.put(&key, body.as_bytes());
        if write.is_err() {
            let skip = || failed("not done, because the write failed");
            return steps.zip([write, skip(), skip(), skip()]).collect();
        }
        let read = match self.get(&key) {
            Ok(Some(read)) if read == body.as_bytes() => Ok(()),
            Ok(Some(_)) => failed("the object read back is different"),
            Ok(None) => failed("the object written is not found"),
            Err(error) => Err(error),
        };
        let list = match self.list("check/") {
            Ok(keys) if keys.contains(&key) => Ok(()),
            Ok(_) => failed("the list misses it"),
            Err(error) => Err(error),
        };
        steps.zip([write, read, list, self.delete(&key)]).collect()
    }

    /// Replaces the bucket lifecycle rules with `rules`, in the form that
    /// `reproit init` prints. `Ok(false)` when this kind cannot set them. It
    /// refuses when the bucket has a rule that Repro It did not write.
    pub fn set_lifecycle(&self, rules: &Value) -> Result<bool, SinkError> {
        let Store::Remote(store) = self else {
            return Ok(false);
        };
        let Some(current) = store.remote.lifecycle(None) else {
            return Ok(false);
        };
        let none =
            |body: &[u8]| error_code(body).is_some_and(|c| c == "NoSuchLifecycleConfiguration");
        let current = match current {
            Ok((StatusCode::NOT_FOUND, body)) if none(&body) => Vec::new(),
            current => store.checked("GET lifecycle", "", current)?,
        };
        if !current.is_empty() && store.remote.foreign_rules(&current, rules) {
            let why = "the bucket has lifecycle rules that Repro It did not write";
            let hint = " Merge them with the rules below, because a replace drops them.";
            return Err(store.error("PUT lifecycle", "", why, hint));
        }
        let Some(set) = store.remote.lifecycle(Some(rules)) else {
            return Ok(false);
        };
        store.checked("PUT lifecycle", "", set).map(|_| true)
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

    /// Deletes at most `most` captures and `subjects/` index objects of a local store from before
    /// `cutoff_ms`, from their IDs (the app cannot open a capture), and removes empty subject
    /// folders. Buckets expire through their `init` rules.
    pub fn delete_expired(&self, cutoff_ms: u64, most: usize) -> usize {
        let Store::Local(root) = self else {
            return 0;
        };
        let captured_ms = |key: &str| key.rsplit('/').next()?.split('-').nth(1)?.parse().ok();
        let old = |key: &&String| captured_ms(key).is_some_and(|at: u64| at < cutoff_ms);
        let folders = std::fs::read_dir(root.join("subjects")).into_iter();
        let names = folders.flatten().flatten().take(INDEX_FOLDERS);
        let subjects = names.filter_map(|e| Some(format!("subjects/{}/", e.file_name().to_str()?)));
        let mut deleted = 0;
        for dir in std::iter::once("captures/".to_owned()).chain(subjects) {
            let keys = self.list(&dir).unwrap_or_default();
            let expired = keys.iter().filter(old).take(most - deleted);
            deleted += expired.filter(|key| self.delete(key).is_ok()).count();
            if dir.starts_with("subjects/") {
                let _ = std::fs::remove_dir(local_path(root, &dir));
            }
            if deleted == most {
                break;
            }
        }
        deleted
    }
}

impl RemoteStore {
    fn object(&self, method: &Method, key: &str, body: &[u8]) -> Found {
        let name = object_name(&self.prefix, key);
        let result = self.remote.object(method, &name, body);
        // A missing bucket is an error, also on a read or a delete.
        let bucket = |code: String| ["NoSuchBucket", "ContainerNotFound"].contains(&code.as_str());
        if let Ok((StatusCode::NOT_FOUND, body)) = &result
            && *method != Method::PUT
            && !error_code(body).is_some_and(bucket)
        {
            return Ok(None);
        }
        self.checked(method.as_str(), &name, result).map(Some)
    }

    fn list(&self, prefix: &str) -> Result<Vec<String>, SinkError> {
        let full = object_name(&self.prefix, prefix);
        let strip = object_name(&self.prefix, "");
        let (mut keys, mut token) = (Vec::new(), None);
        for _ in 0..LIST_PAGES {
            let page = self.checked("LIST", &full, self.remote.list(&full, token.as_deref()))?;
            let invalid = || self.error("LIST", &full, "the list response is not valid", "");
            let (names, next) = self.remote.parse(&page).ok_or_else(invalid)?;
            let relative = names.iter().filter_map(|name| name.strip_prefix(&strip));
            keys.extend(relative.map(Into::into));
            token = next;
            if token.is_none() {
                keys.sort();
                return Ok(keys);
            }
        }
        Err(self.error("LIST", &full, &format!("more than {LIST_PAGES} pages"), ""))
    }

    /// The body of a response with a success status, or an error with the
    /// status, the provider's error code, and a hint.
    fn checked(&self, method: &str, name: &str, sent: Response) -> Result<Vec<u8>, SinkError> {
        let host = self.target.0.split('/').nth(2).unwrap_or_default();
        let (reason, hint) = match sent {
            Ok((status, body)) if status.is_success() => return Ok(body),
            Ok((status, body)) => {
                let code = error_code(&body);
                let hint = self.status_hint(status.as_u16(), code.as_deref().unwrap_or_default());
                let canonical = status.canonical_reason();
                let text = code.as_deref().or(canonical).unwrap_or_default();
                (format!("{} {text}", status.as_u16()), hint)
            }
            Err(http::Failure(http::Cause::Connect, reason)) => {
                let origin = self.target.1.unwrap_or("the network");
                let reason = format!("cannot connect to {host}: {reason}");
                (reason, format!(" Check {origin}."))
            }
            Err(http::Failure(http::Cause::Tls, reason)) => {
                (reason, format!(" Check the TLS certificate of {host}."))
            }
            Err(http::Failure(http::Cause::Other, reason)) => (reason, String::new()),
        };
        Err(self.error(method, name, &reason, &hint))
    }

    /// One hint for the common cause of an error status.
    fn status_hint(&self, status: u16, code: &str) -> String {
        let (s3, aws) = (self.kind == "S3", self.target.1.is_none());
        let bucket = self.target.0.rsplit('/').next().unwrap_or_default();
        let word = if self.kind == "Azure" {
            "container"
        } else {
            "bucket"
        };
        let hint = match (status, code) {
            (404, _) => return format!(" Create the {word} {bucket}, or fix [sink] url."),
            (301, _) | (_, "AuthorizationHeaderMalformed") => {
                "Set [sink] region to the bucket region"
            }
            (401 | 403, _) if s3 && aws => {
                "For MinIO or another S3-compatible store, set [sink] endpoint"
            }
            (401 | 403, _) if s3 => "Check the access key and secret for this host",
            (401 | 403, _) => "Check the credentials for this host",
            _ => return String::new(),
        };
        format!(" {hint}.")
    }

    fn error(&self, method: &str, name: &str, reason: &str, hint: &str) -> SinkError {
        let url = format!("{}/{name}", self.target.0);
        SinkError::Request(self.kind, method.into(), url, reason.into(), hint.into())
    }
}

/// The provider's error code: `<Code>` in S3 and Azure XML, or the reason
/// in GCS JSON. Only a short word, because the body is not trusted.
fn error_code(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let xml = http::xml_values(&text, "Code").into_iter().next();
    let json = || serde_json::from_slice::<serde_json::Value>(body).ok();
    let json = || Some(json()?["error"]["errors"][0]["reason"].as_str()?.to_owned());
    let word = |code: &String| code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric());
    xml.or_else(json)
        .filter(|code| !code.is_empty() && word(code))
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

    /// Step 14: the app deletes expired captures of a `dir` sink at start,
    /// at most `most` each time. A capture at the cutoff stays.
    #[test]
    fn expired_captures_go_at_and_beyond_the_cutoff_within_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let names = ["f-999-0a", "s-500-1b", "f-1000-2c", "s-2000-3d", "other"];
        for name in names {
            store.put(&format!("captures/{name}.json"), b"{}").unwrap();
        }
        assert_eq!(store.delete_expired(1000, 1), 1);
        assert_eq!(store.delete_expired(1000, 10), 1);
        assert_eq!(store.delete_expired(1000, 10), 0);
        let left = ["captures/f-1000-2c.json", "captures/other.json"];
        assert_eq!(
            store.list("captures/").unwrap(),
            [left[0], left[1], "captures/s-2000-3d.json"]
        );
    }

    /// Decision 242: the subject index of a `dir` sink expires with the
    /// captures, and a subject folder with no index object left is removed.
    #[test]
    fn expired_subject_index_objects_go_with_the_captures() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        for key in [
            "subjects/aa/f-999-0a",
            "subjects/aa/f-2000-1b",
            "subjects/bb/s-500-2c",
        ] {
            store.put(&format!("{key}.json"), b"").unwrap();
        }
        assert_eq!(store.delete_expired(1000, 10), 2);
        assert_eq!(
            store.list("subjects/aa/").unwrap(),
            ["subjects/aa/f-2000-1b.json"]
        );
        assert!(
            !dir.path().join("subjects/bb").exists(),
            "an empty subject folder stays"
        );
        assert!(dir.path().join("subjects/aa").exists());
        // The bound counts the captures and the index objects together.
        store.put("captures/f-1-0a.json", b"{}").unwrap();
        store.put("subjects/cc/f-1-0a.json", b"").unwrap();
        assert_eq!(store.delete_expired(1000, 1), 1);
        assert_eq!(store.delete_expired(1000, 1), 1);
        assert_eq!(store.delete_expired(1000, 1), 0);
    }

    #[test]
    fn check_runs_four_steps_on_a_local_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let checked = store.check();
        let steps: Vec<_> = checked
            .iter()
            .map(|(step, result)| (*step, result.is_ok()))
            .collect();
        let ok = [
            ("write", true),
            ("read", true),
            ("list", true),
            ("delete", true),
        ];
        assert_eq!(steps, ok);
        assert_eq!(store.list("check/").unwrap(), Vec::<String>::new());

        // A store root that is a file: the write fails and nothing else runs.
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let checked = Store::Local(file).check();
        assert!(
            checked[0]
                .1
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("local store")
        );
        for (_, result) in &checked[1..] {
            let text = result.as_ref().unwrap_err().to_string();
            assert!(
                text.ends_with("not done, because the write failed"),
                "{text}"
            );
        }
    }

    fn s3(sink_endpoint: Option<&str>, region: Option<&str>, env: &[(&str, &str)]) -> Store {
        let sink = Sink {
            url: "s3://caps/app".into(),
            endpoint: sink_endpoint.map(Into::into),
            region: region.map(Into::into),
            retention_days: None,
            public_key: None,
        };
        let env = [
            &[("AWS_ACCESS_KEY_ID", "KEY"), ("AWS_SECRET_ACCESS_KEY", "s")],
            env,
        ]
        .concat();
        Store::remote(&sink, sink.location().unwrap(), http::stub::env(&env)).unwrap()
    }

    #[test]
    fn s3_endpoint_and_region_follow_the_order() {
        let (s3_env, any_env) = (
            ("AWS_ENDPOINT_URL_S3", "http://s3env:1"),
            ("AWS_ENDPOINT_URL", "http://any:2/"),
        );
        let describe = |sink, env: &[(&str, &str)]| s3(sink, None, env).describe();
        assert_eq!(
            describe(Some("http://conf:3"), &[s3_env, any_env]),
            "S3 http://conf:3/caps"
        );
        assert_eq!(describe(None, &[any_env, s3_env]), "S3 http://s3env:1/caps");
        assert_eq!(describe(None, &[any_env]), "S3 http://any:2/caps");
        let aws = |region, env: &[(&str, &str)]| s3(None, region, env).describe();
        assert_eq!(aws(None, &[]), "S3 https://s3.us-east-1.amazonaws.com/caps");
        let regions = [
            ("AWS_REGION", "eu-west-1"),
            ("AWS_DEFAULT_REGION", "ap-south-1"),
        ];
        assert_eq!(
            aws(None, &regions[1..]),
            "S3 https://s3.ap-south-1.amazonaws.com/caps"
        );
        assert_eq!(
            aws(None, &regions),
            "S3 https://s3.eu-west-1.amazonaws.com/caps"
        );
        assert_eq!(
            aws(Some("us-west-2"), &regions),
            "S3 https://s3.us-west-2.amazonaws.com/caps"
        );
        // The region signs requests to a custom endpoint too.
        let stub = http::stub::serve(|_| (200, String::new()));
        s3(Some(&stub.url), Some("eu-north-1"), &[])
            .put("a.json", b"{}")
            .unwrap();
        assert!(stub.requests("put /caps/app/a.json")[0].contains("/eu-north-1/s3/aws4_request"));
        let bad = ["http://user:pass@h", "http://h/?x=1", "ftp://h", "h:9000"];
        for url in bad {
            let sink = Sink {
                endpoint: Some(url.into()),
                ..s3_sink()
            };
            let error = Store::remote(&sink, sink.location().unwrap(), http::stub::env(&[]));
            let text = error.err().unwrap().to_string();
            assert!(
                text.contains("[sink] endpoint is not") && !text.contains("pass"),
                "{text}"
            );
        }
    }

    fn s3_sink() -> Sink {
        Sink {
            url: "s3://caps/app".into(),
            endpoint: None,
            region: None,
            retention_days: None,
            public_key: None,
        }
    }

    #[test]
    fn a_cloud_url_fails_with_a_clear_error() {
        let sink = Sink {
            url: "cloud://team".into(),
            ..s3_sink()
        };
        let Err(error) = Store::open(Some(&sink), "/".as_ref()) else {
            panic!("a cloud:// sink opened");
        };
        assert_eq!(error.to_string(), format!("sink configuration: {NO_CLOUD}"));
    }

    fn put_error(store: &Store) -> String {
        store.put("captures/a.json", b"{}").unwrap_err().to_string()
    }

    #[test]
    fn errors_name_the_target_and_give_a_hint() {
        let xml = |code: &str| format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code></Error>");
        let denied = xml("InvalidAccessKeyId");
        let stub = http::stub::serve(move |_| (403, denied.clone()));
        let env = [("AWS_ENDPOINT_URL_S3", stub.url.as_str())];
        let custom = s3(None, None, &env);
        let url = format!("{}/caps/app/captures/a.json", stub.url);
        assert_eq!(
            put_error(&custom),
            format!(
                "S3 PUT {url}: 403 InvalidAccessKeyId. Check the access key and secret for this host."
            )
        );
        let mut aws = s3(None, None, &env);
        if let Store::Remote(remote) = &mut aws {
            remote.target.1 = None;
        }
        assert!(put_error(&aws).ends_with(
            "403 InvalidAccessKeyId. For MinIO or another S3-compatible store, set [sink] endpoint."
        ));

        let missing = xml("NoSuchBucket");
        let stub = http::stub::serve(move |_| (404, missing.clone()));
        let store = s3(Some(&stub.url), None, &[]);
        let text = store.get("captures/a.json").unwrap_err().to_string();
        assert_eq!(
            text,
            format!(
                "S3 GET {}/caps/app/captures/a.json: 404 NoSuchBucket. Create the bucket caps, or fix [sink] url.",
                stub.url
            )
        );

        let refused = s3(Some("http://127.0.0.1:1"), None, &[]);
        let text = put_error(&refused);
        assert!(text.starts_with("S3 PUT http://127.0.0.1:1/caps/app/captures/a.json: cannot connect to 127.0.0.1:1: "), "{text}");
        assert!(text.ends_with(". Check [sink] endpoint."), "{text}");
    }

    #[test]
    fn tls_errors_and_sas_tokens_stay_out_of_the_text() {
        // A server that answers TLS with plain HTTP.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                use std::io::{Read as _, Write as _};
                // The hello is read before the answer, and the rest until
                // the client closes: on Windows a socket closed with unread
                // bytes resets the connection, and the client then sees an
                // abort and not a TLS error.
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let _ = (&stream).read(&mut [0_u8; 4_096]);
                let _ = (&stream).write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
                let _ = std::io::copy(&mut (&stream), &mut std::io::sink());
            }
        });
        let text = put_error(&s3(Some(&format!("https://{address}")), None, &[]));
        assert!(
            text.ends_with(&format!(". Check the TLS certificate of {address}.")),
            "{text}"
        );

        let stub = http::stub::serve(|_| {
            (
                403,
                "<Error><Code>AuthenticationFailed</Code></Error>".into(),
            )
        });
        let sink = Sink {
            url: "azure://acct/caps/app".into(),
            endpoint: Some(stub.url.clone()),
            ..s3_sink()
        };
        let env = http::stub::env(&[("AZURE_STORAGE_SAS_TOKEN", "sv=1&sig=SECRETSIG")]);
        let store = Store::remote(&sink, sink.location().unwrap(), env).unwrap();
        let text = store.list("captures/").unwrap_err().to_string();
        assert_eq!(
            text,
            format!(
                "Azure LIST {}/caps/app/captures/: 403 AuthenticationFailed. Check the credentials for this host.",
                stub.url
            )
        );
        assert!(stub.requests("get /caps?")[0].contains("sig=secretsig"));
    }
}
