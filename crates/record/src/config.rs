//! `reproit.toml`: how to build and start the app, where captures go, and the
//! compare, redaction, and check rules. The CLI and the SDKs read the same
//! file through this one parser.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::limits::{
    JOURNAL_MIB, JOURNAL_MIB_MAX, JOURNAL_MIB_MIN, RETENTION_DAYS, RETENTION_DAYS_MAX,
};
use crate::outcome::Verdict;

pub const FILE_NAME: &str = "reproit.toml";

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub app: App,
    pub sink: Option<Sink>,
    #[serde(default)]
    pub compare: Compare,
    #[serde(default)]
    pub redact: Redact,
    #[serde(default)]
    pub check: Check,
    #[serde(default)]
    pub capture: CaptureRules,
    #[serde(default)]
    pub seeded: Seeded,
    #[serde(default)]
    pub record: RecordRules,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecordRules {
    pub sample: SampleRate,
}

/// The part (0.0 to 1.0) of inbound requests that record in full. A request
/// outside it runs as in `off` mode, but a failure in it is still captured.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct SampleRate(f64);

impl SampleRate {
    pub const ALL: SampleRate = SampleRate(1.0);

    pub fn is_all(self) -> bool {
        self.0 >= 1.0
    }

    /// True when a request with this uniform random number records in full.
    pub fn admits(self, random: u64) -> bool {
        // The cast saturates. 1.0 is handled first, because `u64::MAX` would refuse one value.
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let threshold = (self.0 * (u64::MAX as f64)) as u64;
        self.is_all() || random < threshold
    }
}

impl Default for SampleRate {
    fn default() -> SampleRate {
        SampleRate::ALL
    }
}

impl TryFrom<f64> for SampleRate {
    type Error = String;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        if !(0.0..=1.0).contains(&value) {
            return Err(format!("[record] sample must be 0.0 to 1.0, not {value}"));
        }
        // -0.0 is in the range. It is stored as 0.0.
        Ok(SampleRate(value.abs()))
    }
}

impl From<SampleRate> for f64 {
    fn from(value: SampleRate) -> f64 {
        value.0
    }
}

/// `[seeded]`: the local servers for seeded replay when there is no Docker
/// or Podman, and a schema command for apps that do not migrate at startup.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Seeded {
    /// The directory with the Postgres `initdb`, `postgres`, and `psql`.
    pub postgres: Option<std::path::PathBuf>,
    /// The directory with the MySQL `mysqld`, `mysql`, `mysqldump`, and `mysqladmin`.
    pub mysql: Option<std::path::PathBuf>,
    /// The `redis-server` program.
    pub redis: Option<std::path::PathBuf>,
    /// The directory with `mongod` and `mongosh`.
    pub mongodb: Option<std::path::PathBuf>,
    /// A command that creates the schema, run with `DATABASE_URL` set to the
    /// seeded database before the app starts (`npx prisma migrate deploy`).
    pub migrate: Option<String>,
}

/// `[capture]`: which operations count as failures, and whether the app
/// may start with capture off.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureRules {
    /// An error-level log inside an operation is a failure.
    pub error_logs: bool,
    /// The crash journal size in MiB, `JOURNAL_MIB_MIN` to `JOURNAL_MIB_MAX`.
    pub journal_mib: u32,
    /// A start with record mode off fails (decision 256). Read through
    /// `capture_required`.
    pub required: bool,
}

/// Whether the text of a `reproit.toml` sets `[capture] required` to a
/// value other than `false` (decision 256). It reads the raw TOML, so a
/// file that the full parse refuses for another reason still states the
/// request. A value that is not a boolean counts as a request.
pub fn capture_required(text: &str) -> bool {
    let table: toml::Table = text.parse().unwrap_or_default();
    let required = table.get("capture").and_then(|c| c.get("required"));
    required.is_some_and(|value| value.as_bool() != Some(false))
}

impl Default for CaptureRules {
    fn default() -> CaptureRules {
        CaptureRules {
            error_logs: true,
            journal_mib: JOURNAL_MIB,
            required: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    /// A shell command. `check` runs it before replay.
    pub build: Option<String>,
    /// The start command, split with POSIX shell rules. It must start the app
    /// directly, so the sandbox and the debugger can wrap it.
    pub start: String,
    /// The TCP port in `record` mode. Replay does not use it.
    pub port: Option<u16>,
}

impl App {
    pub fn start_argv(&self) -> Result<Vec<String>, ConfigError> {
        let argv = shell_split(&self.start)?;
        if argv.is_empty() {
            return Err(ConfigError::Invalid("[app] start is empty".into()));
        }
        Ok(argv)
    }
}

/// `[sink]`. The scheme of `url` selects the sink.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "SinkKeys")]
pub struct Sink {
    /// `s3://bucket/prefix`, `gs://bucket/prefix`, `azure://account/container/prefix`,
    /// or a path or `dir://` and an absolute path. Without it, captures stay
    /// in `.reproit/`.
    pub url: String,
    /// The endpoint of an emulator or an S3-compatible store (`MinIO`).
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub retention_days: Option<u32>,
    /// The age public key that the SDK seals each capture to.
    pub public_key: Option<String>,
}

/// The keys of `[sink]` as written, so that a removed key gets a clear error
/// instead of the generic unknown-key error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SinkKeys {
    kind: Option<serde::de::IgnoredAny>,
    #[serde(default = "local_url")]
    url: String,
    endpoint: Option<String>,
    region: Option<String>,
    retention_days: Option<u32>,
    public_key: Option<String>,
}

impl TryFrom<SinkKeys> for Sink {
    type Error = &'static str;

    fn try_from(keys: SinkKeys) -> Result<Sink, Self::Error> {
        if keys.kind.is_some() {
            return Err("[sink] kind is removed: delete the kind line, because the \
                        scheme of url selects the sink");
        }
        Ok(Sink {
            url: keys.url,
            endpoint: keys.endpoint,
            region: keys.region,
            retention_days: keys.retention_days,
            public_key: keys.public_key,
        })
    }
}

fn local_url() -> String {
    ".reproit".into()
}

/// Where a sink keeps its objects. The names are checked, so they are safe in a URL path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkLocation {
    S3 {
        bucket: String,
        prefix: String,
    },
    Gcs {
        bucket: String,
        prefix: String,
    },
    Azure {
        account: String,
        container: String,
        prefix: String,
    },
    /// A relative path is relative to the project root.
    Dir(std::path::PathBuf),
    Cloud,
}

impl Sink {
    pub fn retention_days(&self) -> u32 {
        self.retention_days.unwrap_or(RETENTION_DAYS)
    }

    /// The checks of `[sink]`. `init` runs them before `[app]` is complete.
    pub fn check(&self) -> Result<(), ConfigError> {
        self.location()?;
        if !(1..=RETENTION_DAYS_MAX).contains(&self.retention_days()) {
            let reason = format!("[sink] retention_days must be 1 to {RETENTION_DAYS_MAX}");
            return Err(ConfigError::Invalid(reason));
        }
        Ok(())
    }

    pub fn location(&self) -> Result<SinkLocation, ConfigError> {
        let url = self.url.as_str();
        Ok(if url.starts_with("s3://") {
            let [bucket, prefix] = self.names("s3://")?;
            SinkLocation::S3 { bucket, prefix }
        } else if url.starts_with("gs://") {
            let [bucket, prefix] = self.names("gs://")?;
            SinkLocation::Gcs { bucket, prefix }
        } else if url.starts_with("azure://") {
            let [account, container, prefix] = self.names("azure://")?;
            SinkLocation::Azure {
                account,
                container,
                prefix,
            }
        } else if url.starts_with("cloud://") {
            SinkLocation::Cloud
        } else if let Some(path) = url.strip_prefix("dir://") {
            // After `dir://` the path must be absolute on this host:
            // `dir:///var/caps`, or `dir://C:\caps` on Windows.
            if !std::path::Path::new(path).is_absolute() {
                return Err(self.invalid("expected dir:// and an absolute path"));
            }
            SinkLocation::Dir(path.into())
        } else if url.is_empty() || url.contains("://") {
            // An unknown scheme (`gcs://`) must not become a local directory.
            return Err(self.invalid("expected s3://, gs://, azure://, dir://, or a path"));
        } else {
            SinkLocation::Dir(url.into())
        })
    }

    /// The `N - 1` names after `scheme`, then the prefix as the last item.
    fn names<const N: usize>(&self, scheme: &str) -> Result<[String; N], ConfigError> {
        let rest = self.url.strip_prefix(scheme);
        let rest = rest.ok_or_else(|| self.invalid(&format!("expected {scheme}")))?;
        let mut parts = [""; N];
        for (part, text) in parts.iter_mut().zip(rest.splitn(N, '/')) {
            *part = text;
        }
        parts[N - 1] = parts[N - 1].trim_matches('/');
        let prefix = parts[N - 1];
        if !parts[..N - 1].iter().all(|name| valid_name(name))
            || !(prefix.is_empty() || prefix.split('/').all(valid_name))
        {
            return Err(self.invalid("a name or the prefix is not valid"));
        }
        Ok(parts.map(str::to_owned))
    }

    fn invalid(&self, why: &str) -> ConfigError {
        ConfigError::Invalid(format!("[sink] url {:?}: {why}", shown_url(&self.url)))
    }
}

/// A sink URL for output, with no user info and no query: they can hold a
/// credential, and output goes to logs (decision 250).
pub fn shown_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (rest, query) = match rest.find(['?', '#']) {
        Some(at) => (&rest[..at], "?***"),
        None => (rest, ""),
    };
    let host_end = rest.find('/').unwrap_or(rest.len());
    let rest = match rest[..host_end].rfind('@') {
        Some(at) => format!("***{}", &rest[at..]),
        None => rest.to_owned(),
    };
    format!("{scheme}://{rest}{query}")
}

/// A TOML error with its line number and the key of that line, but without
/// the value that toml quotes with the line: it can hold a secret, such as a
/// password in a URL.
pub fn toml_error(text: &str, error: &toml::de::Error) -> String {
    let message = error.message().trim_end();
    let Some(start) = error.span().map(|span| span.start.min(text.len())) else {
        return message.to_owned();
    };
    let before = text.as_bytes().get(..start).unwrap_or_default();
    let line = before.split(|&b| b == b'\n').count();
    let line_start = before
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |at| at + 1);
    let content = text.get(line_start..).and_then(|rest| rest.lines().next());
    let key = content.and_then(|content| Some(content.split_once('=')?.0.trim()));
    // Only a bare key: text before an `=` in a value can be a URL with a password.
    let bare = |c: char| c.is_ascii_alphanumeric() || "_-. ".contains(c);
    match key.filter(|key| !key.is_empty() && key.len() <= 64 && key.chars().all(bare)) {
        Some(key) => format!("line {line}, {key}: {message}"),
        None => format!("line {line}: {message}"),
    }
}

/// A bucket, account, container, or prefix segment: ASCII letters, digits,
/// `-`, `_`, and `.`, but not `.` or `..`.
fn valid_name(name: &str) -> bool {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    !matches!(name, "" | "." | "..") && name.bytes().all(valid)
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Compare {
    pub ignore: Vec<IgnoreRule>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Redact {
    /// JSON paths in request and response bodies. The last name also applies
    /// at any depth in dependency results and as a query parameter.
    pub fields: Vec<JsonPath>,
    /// More secret header names, besides the defaults, in any case.
    pub headers: Vec<String>,
    /// Environment variables with no secret whose values are stored and
    /// replayed as they are, because a library branches on them (a region).
    pub keep_env: Vec<String>,
    /// JSON paths whose strings default masking leaves raw (decision 244).
    /// The last name also names an SQL column, as for `fields`.
    pub keep: Vec<JsonPath>,
    /// Routes (`POST /files`) whose request bodies default masking leaves
    /// raw: a text body has no path, and a mask changes its length.
    pub keep_bodies: Vec<String>,
    /// What the SDKs do with the lines of the app's own loggers (decision 257).
    pub app_logs: AppLogs,
}

/// `[redact] app_logs`: `mask` (the default) masks personal data and secrets
/// in the lines that the app's loggers write. `raw` writes them as they are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AppLogs {
    #[default]
    Mask,
    Raw,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub block: Vec<Verdict>,
}

impl Default for Check {
    fn default() -> Check {
        Check {
            block: Verdict::DEFAULT_BLOCK.to_vec(),
        }
    }
}

/// One `[compare] ignore` entry: a JSON path in the response body, or `header:<name>`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum IgnoreRule {
    Body(JsonPath),
    Header(String),
}

impl TryFrom<String> for IgnoreRule {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.strip_prefix("header:") {
            Some(name) if !name.is_empty() => Ok(IgnoreRule::Header(name.to_ascii_lowercase())),
            Some(_) => Err("ignore rule header: has no header name".into()),
            None => JsonPath::try_from(value).map(IgnoreRule::Body),
        }
    }
}

impl From<IgnoreRule> for String {
    fn from(value: IgnoreRule) -> String {
        match value {
            IgnoreRule::Body(path) => path.text,
            IgnoreRule::Header(name) => format!("header:{name}"),
        }
    }
}

/// A JSON path subset: `$`, then `.name`, `..name` (any depth), `[n]`, or `[*]`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct JsonPath {
    text: String,
    segments: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Segment {
    Field(String),
    AnyDepth(String),
    Index(usize),
    AllItems,
}

impl JsonPath {
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn last_field(&self) -> Option<&str> {
        match self.segments.last() {
            Some(Segment::Field(name) | Segment::AnyDepth(name)) => Some(name),
            _ => None,
        }
    }

    pub fn visit_mut(&self, root: &mut Value, visit: &mut dyn FnMut(&mut Value)) {
        visit_segments(root, &self.segments, visit);
    }

    pub fn remove(&self, root: &mut Value) {
        let Some((last, parents)) = self.segments.split_last() else {
            return;
        };
        let mut remove_last = |parent: &mut Value| match (last, parent) {
            (Segment::Field(name), Value::Object(map)) => {
                map.remove(name);
            }
            (Segment::AnyDepth(name), value) => holders(value, name, &mut |map| {
                map.remove(name);
            }),
            (Segment::Index(index), Value::Array(items)) if *index < items.len() => {
                items.remove(*index);
            }
            (Segment::AllItems, Value::Array(items)) => items.clear(),
            _ => {}
        };
        visit_segments(root, parents, &mut remove_last);
    }
}

fn visit_segments(value: &mut Value, segments: &[Segment], visit: &mut dyn FnMut(&mut Value)) {
    let Some((first, rest)) = segments.split_first() else {
        visit(value);
        return;
    };
    let child = match (first, value) {
        (Segment::Field(name), Value::Object(map)) => map.get_mut(name),
        (Segment::Index(index), Value::Array(items)) => items.get_mut(*index),
        (Segment::AllItems, Value::Array(items)) => {
            for child in items {
                visit_segments(child, rest, visit);
            }
            None
        }
        (Segment::AnyDepth(name), value) => {
            let mut found = |map: &mut Map<_, _>| visit_segments(&mut map[name], rest, visit);
            holders(value, name, &mut found);
            None
        }
        _ => None,
    };
    if let Some(child) = child {
        visit_segments(child, rest, visit);
    }
}

/// Calls `found` with each object that holds the key `name`, at any depth,
/// but not below a match. `found` may index the object by `name`.
fn holders(value: &mut Value, name: &str, found: &mut dyn FnMut(&mut Map<String, Value>)) {
    let children = match value {
        Value::Object(map) => {
            if map.contains_key(name) {
                found(map);
            }
            let others = map.iter_mut().filter(|(key, _)| *key != name);
            others.map(|(_, child)| child).collect()
        }
        Value::Array(items) => items.iter_mut().collect(),
        _ => Vec::new(),
    };
    for child in children {
        holders(child, name, found);
    }
}

impl TryFrom<String> for JsonPath {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let segments =
            parse_path(&text).map_err(|reason| format!("JSON path {text:?}: {reason}"))?;
        Ok(JsonPath { text, segments })
    }
}

impl From<JsonPath> for String {
    fn from(value: JsonPath) -> String {
        value.text
    }
}

fn parse_path(text: &str) -> Result<Vec<Segment>, String> {
    let mut rest = text.strip_prefix('$').ok_or("must start with $")?;
    let mut segments = Vec::new();
    while !rest.is_empty() {
        let (segment, tail) = if let Some(after) = rest.strip_prefix("..") {
            take_name(after, Segment::AnyDepth)?
        } else if let Some(after) = rest.strip_prefix('.') {
            take_name(after, Segment::Field)?
        } else if let Some(after) = rest.strip_prefix('[') {
            let (inside, tail) = after.split_once(']').ok_or("has an unclosed [")?;
            let segment = match inside {
                "*" => Segment::AllItems,
                index => Segment::Index(index.parse().map_err(|_| "has a bad index")?),
            };
            (segment, tail)
        } else {
            return Err(format!("unexpected text {rest:?}"));
        };
        segments.push(segment);
        rest = tail;
    }
    if segments.is_empty() {
        return Err("selects the whole document".into());
    }
    Ok(segments)
}

fn take_name(text: &str, segment: fn(String) -> Segment) -> Result<(Segment, &str), String> {
    let end = text.find(['.', '[']).unwrap_or(text.len());
    let name = &text[..end];
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.is_empty() || !name.chars().all(valid) {
        return Err(format!("bad field name {name:?}"));
    }
    Ok((segment(name.to_owned()), &text[end..]))
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("{path} is not valid: {reason}")]
    Parse { path: String, reason: String },
    #[error("{0}")]
    Invalid(String),
}

impl Config {
    pub fn parse(text: &str, path: &str) -> Result<Config, ConfigError> {
        let config: Config = toml::from_str(text).map_err(|error| ConfigError::Parse {
            path: path.to_owned(),
            reason: toml_error(text, &error),
        })?;
        config.app.start_argv()?;
        if !(JOURNAL_MIB_MIN..=JOURNAL_MIB_MAX).contains(&config.capture.journal_mib) {
            let reason =
                format!("[capture] journal_mib must be {JOURNAL_MIB_MIN} to {JOURNAL_MIB_MAX}");
            return Err(ConfigError::Invalid(reason));
        }
        config.sink.as_ref().map_or(Ok(()), Sink::check)?;
        Ok(config)
    }

    pub fn load(path: &std::path::Path) -> Result<Config, ConfigError> {
        let display = path.display().to_string();
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: display.clone(),
            source,
        })?;
        Config::parse(&text, &display)
    }
}

/// Splits a command with POSIX shell quoting: single quotes, double quotes,
/// and backslash escapes outside single quotes.
pub fn shell_split(text: &str) -> Result<Vec<String>, ConfigError> {
    let mut words = Vec::new();
    // `None` between words. A quoted empty string still makes a word.
    let mut current: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            words.extend(current.take());
            continue;
        }
        let word = current.get_or_insert_default();
        match c {
            '\'' | '"' => loop {
                match chars.next() {
                    Some(inner) if inner == c => break,
                    Some('\\') if c == '"' => word.extend(chars.next()),
                    Some(inner) => word.push(inner),
                    None => return Err(ConfigError::Invalid(format!("unclosed {c} in command"))),
                }
            },
            '\\' => word.extend(chars.next()),
            c => word.push(c),
        }
    }
    words.extend(current);
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
[app]
build = "cargo build --release"
start = "./target/release/todo"
port = 8080

[sink]
url = "s3://acme-captures/todo"

[compare]
ignore = ["$.updated_at", "header:x-request-id"]

[redact]
fields = ["$.email", "$.password"]
"#;

    #[test]
    fn design_example_parses() {
        let config = Config::parse(EXAMPLE, "reproit.toml").unwrap();
        assert_eq!(config.app.start_argv().unwrap(), ["./target/release/todo"]);
        assert_eq!(
            config.sink.unwrap().location().unwrap(),
            SinkLocation::S3 {
                bucket: "acme-captures".into(),
                prefix: "todo".into()
            }
        );
        assert_eq!(config.compare.ignore.len(), 2);
        assert_eq!(config.check.block, Verdict::DEFAULT_BLOCK.to_vec());
        assert_eq!(
            config.redact.fields[0].segments(),
            [Segment::Field("email".into())]
        );
    }

    #[test]
    fn unknown_keys_and_bad_paths_are_rejected() {
        let unknown = "[app]\nstart = \"x\"\nstrat = \"y\"\n";
        assert!(Config::parse(unknown, "t").is_err());
        let bad_path = "[app]\nstart = \"x\"\n[redact]\nfields = [\"email\"]\n";
        assert!(Config::parse(bad_path, "t").is_err());
        let bad_block = "[app]\nstart = \"x\"\n[check]\nblock = [\"broken\"]\n";
        assert!(Config::parse(bad_block, "t").is_err());
    }

    #[test]
    fn retention_days_holds_at_its_bounds_and_error_logs_default_on() {
        let parse = |extra: &str| {
            let text = format!("[app]\nstart = \"x\"\n[sink]\nurl = \"c\"\n{extra}");
            Config::parse(&text, "t")
        };
        let default = parse("").unwrap();
        assert_eq!(default.sink.unwrap().retention_days(), RETENTION_DAYS);
        assert!(default.capture.error_logs);
        assert!(parse("retention_days = 1").is_ok());
        assert!(parse(&format!("retention_days = {RETENTION_DAYS_MAX}")).is_ok());
        assert!(parse("retention_days = 0").is_err());
        assert!(parse(&format!("retention_days = {}", RETENTION_DAYS_MAX + 1)).is_err());
        let off = Config::parse("[app]\nstart = \"x\"\n[capture]\nerror_logs = false\n", "t");
        assert!(!off.unwrap().capture.error_logs);
    }

    /// Decision 250: output never shows a credential in a URL or a TOML line.
    #[test]
    fn errors_leave_out_credentials() {
        let shown = [
            ("s3://KEY:pw@caps/app", "s3://***@caps/app"),
            ("azure://acct/caps?sv=1&sig=x", "azure://acct/caps?***"),
            ("s3://caps/a@b", "s3://caps/a@b"),
            ("/home/a@b?/x", "/home/a@b?/x"),
        ];
        for (url, want) in shown {
            assert_eq!(shown_url(url), want);
        }
        let text = "[app]\nstart = \"x\"\n[sink]\npassword = \"pw-1\"\n";
        let error = Config::parse(text, "reproit.toml").unwrap_err().to_string();
        assert!(
            error.starts_with("reproit.toml is not valid: line 4, password: unknown field"),
            "{error}"
        );
        assert!(!error.contains("pw-1"), "{error}");
        let text = "[app]\nstart = \"x\"\nbuild = [\n  postgres://u:pw-2@h/d?ssl=on\n]\n";
        let error = Config::parse(text, "reproit.toml").unwrap_err().to_string();
        assert!(
            error.starts_with("reproit.toml is not valid: line 4: "),
            "{error}"
        );
        assert!(!error.contains("pw-2"), "{error}");
    }

    #[test]
    fn a_sink_with_only_a_public_key_is_the_local_store() {
        let text = "[app]\nstart = \"x\"\n[sink]\npublic_key = \"age1x\"\n";
        let sink = Config::parse(text, "t").unwrap().sink.unwrap();
        assert_eq!(
            sink.location().unwrap(),
            SinkLocation::Dir(".reproit".into())
        );
        assert_eq!(sink.public_key.as_deref(), Some("age1x"));
    }

    #[test]
    fn journal_mib_holds_at_and_beyond_its_bounds() {
        let parse = |mib: u32| {
            let text = format!("[app]\nstart = \"x\"\n[capture]\njournal_mib = {mib}\n");
            Config::parse(&text, "t").map(|config| config.capture.journal_mib)
        };
        let default = Config::parse("[app]\nstart = \"x\"\n", "t").unwrap();
        assert_eq!(default.capture.journal_mib, 256);
        assert_eq!(parse(16).unwrap(), JOURNAL_MIB_MIN);
        assert_eq!(parse(16_384).unwrap(), JOURNAL_MIB_MAX);
        assert!(parse(15).is_err());
        assert!(parse(16_385).is_err());
    }

    /// Decision 256: only a file that asks, in any form, requires capture.
    #[test]
    fn capture_required_reads_the_raw_request() {
        let with = |capture: &str| format!("[app]\nstart = \"x\"\n[capture]\n{capture}\n");
        assert!(capture_required(&with("required = true")));
        assert!(capture_required(&with("required = \"yes\"")));
        // The full parse refuses this file, and the request still counts.
        assert!(capture_required(&with("required = true\nunknown = 1")));
        assert!(
            Config::parse(&with("required = true"), "t")
                .unwrap()
                .capture
                .required
        );
        assert!(!capture_required(&with("required = false")));
        assert!(!capture_required(&with("error_logs = true")));
        assert!(!capture_required(""));
        assert!(!capture_required("[capture\nrequired = true"));
    }

    #[test]
    fn record_sample_holds_at_and_beyond_its_bounds() {
        let parse = |value: &str| {
            let text = format!("[app]\nstart = \"x\"\n[record]\nsample = {value}\n");
            Config::parse(&text, "t").map(|config| f64::from(config.record.sample))
        };
        let default = Config::parse("[app]\nstart = \"x\"\n", "t").unwrap();
        assert_eq!(default.record.sample, SampleRate::ALL);
        assert_eq!(parse("0.0").unwrap(), 0.0);
        assert_eq!(parse("1.0").unwrap(), 1.0);
        // TOML integers are numbers too.
        assert_eq!(parse("0").unwrap(), 0.0);
        assert_eq!(parse("1").unwrap(), 1.0);
        assert_eq!(parse("0.25").unwrap(), 0.25);
        assert!(parse("-0.0").unwrap().is_sign_positive());
        for bad in [
            "nan", "-nan", "inf", "-inf", "-0.01", "1.000001", "2", "-1", "\"0.5\"",
        ] {
            let error = parse(bad).unwrap_err().to_string();
            assert!(error.contains("sample"), "{bad}: {error}");
        }
        let unknown = "[app]\nstart = \"x\"\n[record]\nsampel = 0.5\n";
        assert!(Config::parse(unknown, "t").is_err());
    }

    #[test]
    fn a_sample_rate_admits_its_part_of_the_random_numbers() {
        let rate = |value: f64| SampleRate::try_from(value).unwrap();
        for random in [0, 1, u64::MAX / 2, u64::MAX - 1, u64::MAX] {
            assert!(rate(1.0).admits(random));
            assert!(!rate(0.0).admits(random));
        }
        assert!(rate(0.5).admits(u64::MAX / 2 - 1));
        assert!(!rate(0.5).admits(u64::MAX / 2 + 1));
        assert!(SampleRate::ALL.is_all() && !rate(0.999).is_all());
    }

    #[test]
    fn sink_urls_parse_and_bad_ones_are_rejected() {
        let sink = |url: &str| Sink {
            url: url.into(),
            endpoint: None,
            region: None,
            retention_days: None,
            public_key: None,
        };
        let azure = sink("azure://acct/caps/a/b/");
        let expected = SinkLocation::Azure {
            account: "acct".into(),
            container: "caps".into(),
            prefix: "a/b".into(),
        };
        assert_eq!(azure.location().unwrap(), expected);
        let gcs = SinkLocation::Gcs {
            bucket: "b".into(),
            prefix: String::new(),
        };
        assert_eq!(sink("gs://b").location().unwrap(), gcs);
        let s3 = SinkLocation::S3 {
            bucket: "b".into(),
            prefix: "p".into(),
        };
        assert_eq!(sink("s3://b/p").location().unwrap(), s3);
        assert_eq!(
            sink("cloud://team").location().unwrap(),
            SinkLocation::Cloud
        );
        let absolute = if cfg!(windows) {
            "C:\\var\\caps"
        } else {
            "/var/caps"
        };
        let dir = sink(&format!("dir://{absolute}")).location().unwrap();
        assert_eq!(dir, SinkLocation::Dir(absolute.into()));
        let relative = sink("caps").location().unwrap();
        assert_eq!(relative, SinkLocation::Dir("caps".into()));
        for url in [
            "s3:///p",
            "s3://b/../x",
            "gs://b?x/p",
            "azure://acct",
            "dir://relative",
            "dir://",
            "",
            "gcs://b/p",
            "S3://b/p",
            "https://b/p",
        ] {
            assert!(sink(url).location().is_err(), "{url}");
        }
    }

    #[test]
    fn a_sink_kind_is_refused_with_a_clear_error() {
        for kind in ["\"s3\"", "\"dir\"", "\"other\"", "1"] {
            let text = format!("[app]\nstart = \"x\"\n[sink]\nkind = {kind}\nurl = \"s3://b/p\"\n");
            let error = Config::parse(&text, "t").unwrap_err().to_string();
            assert!(error.contains("[sink] kind is removed"), "{kind}: {error}");
            assert!(error.contains("scheme of url selects the sink"), "{error}");
        }
    }

    #[test]
    fn json_paths_parse() {
        let path = JsonPath::try_from("$.items[*].owner..email".to_owned()).unwrap();
        assert_eq!(
            path.segments(),
            [
                Segment::Field("items".into()),
                Segment::AllItems,
                Segment::Field("owner".into()),
                Segment::AnyDepth("email".into()),
            ]
        );
        assert!(JsonPath::try_from("$".to_owned()).is_err());
        assert!(JsonPath::try_from("$.a[x]".to_owned()).is_err());
    }

    #[test]
    fn json_paths_visit_and_remove() {
        let path = |text: &str| JsonPath::try_from(text.to_owned()).unwrap();
        let mut value = serde_json::json!({
            "email": "a@x.io",
            "items": [{"owner": {"email": "b@x.io"}}, {"owner": {"email": "c@x.io"}}],
        });
        let mut seen = Vec::new();
        path("$..email").visit_mut(&mut value, &mut |found| seen.push(found.clone()));
        assert_eq!(seen.len(), 3);
        path("$.items[*].owner.email").remove(&mut value);
        assert_eq!(value["items"][0]["owner"], serde_json::json!({}));
        path("$.email").remove(&mut value);
        assert!(value.get("email").is_none());
        let mut nested = serde_json::json!({
            "a": {"email": {"email": 1}, "b": [{"email": 2}, {"c": 3}]},
            "email": 4,
        });
        let mut seen = Vec::new();
        path("$..email").visit_mut(&mut nested, &mut |found| seen.push(found.clone()));
        // A match is visited, but not the same key below it.
        assert_eq!(seen.len(), 3);
        path("$..email").remove(&mut nested);
        assert_eq!(nested, serde_json::json!({"a": {"b": [{}, {"c": 3}]}}));
    }

    #[test]
    fn shell_split_handles_quotes() {
        let argv = shell_split(r#"node "dist/my server.js" --name='a b' c\ d"#).unwrap();
        assert_eq!(argv, ["node", "dist/my server.js", "--name=a b", "c d"]);
        assert!(shell_split("node 'open").is_err());
        assert!(shell_split("node \"open").is_err());
        assert_eq!(shell_split(" a '' b ").unwrap(), ["a", "", "b"]);
    }
}
