//! `reproit.toml`: how to build and start the app, where captures go, and the
//! compare, redaction, and check rules. The CLI and the SDKs read the same
//! file through this one parser.

use serde::{Deserialize, Serialize};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SinkKind {
    S3,
    Gcs,
    Azure,
    Dir,
    Cloud,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sink {
    pub kind: SinkKind,
    /// `s3://bucket/prefix`, `gs://bucket/prefix`,
    /// `azure://account/container/prefix`, or for `dir` a path or
    /// `dir://` and an absolute path.
    pub url: String,
    /// The endpoint of an emulator or an S3-compatible store, for example
    /// `MinIO`.
    pub endpoint: Option<String>,
    pub region: Option<String>,
}

/// Where a sink keeps its objects. The names are checked, so they are safe
/// in a URL path.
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
    pub fn location(&self) -> Result<SinkLocation, ConfigError> {
        let invalid = |why: &str| ConfigError::Invalid(format!("[sink] url {:?}: {why}", self.url));
        // The names after the scheme, then the prefix as the last item.
        let split = |scheme: &str, names: usize| -> Result<Vec<String>, ConfigError> {
            let rest = self
                .url
                .strip_prefix(scheme)
                .ok_or_else(|| invalid(&format!("expected {scheme}")))?;
            let mut parts: Vec<&str> = rest.splitn(names + 1, '/').collect();
            parts.resize(names + 1, "");
            let prefix = parts[names].trim_matches('/');
            if !parts[..names].iter().all(|name| valid_name(name))
                || !(prefix.is_empty() || prefix.split('/').all(valid_name))
            {
                return Err(invalid("a name or the prefix is not valid"));
            }
            parts[names] = prefix;
            Ok(parts.into_iter().map(str::to_owned).collect())
        };
        Ok(match self.kind {
            SinkKind::S3 | SinkKind::Gcs => {
                let scheme = if self.kind == SinkKind::S3 {
                    "s3://"
                } else {
                    "gs://"
                };
                let mut parts = split(scheme, 1)?;
                let (prefix, bucket) = (parts.remove(1), parts.remove(0));
                if self.kind == SinkKind::S3 {
                    SinkLocation::S3 { bucket, prefix }
                } else {
                    SinkLocation::Gcs { bucket, prefix }
                }
            }
            SinkKind::Azure => {
                let mut parts = split("azure://", 2)?;
                SinkLocation::Azure {
                    prefix: parts.remove(2),
                    container: parts.remove(1),
                    account: parts.remove(0),
                }
            }
            SinkKind::Dir => {
                let path = self.url.strip_prefix("dir://").unwrap_or(&self.url);
                // After `dir://` the path must be absolute on this host:
                // `dir:///var/caps`, or `dir://C:\caps` on Windows.
                let url_form = path.len() < self.url.len();
                if path.is_empty() || (url_form && !std::path::Path::new(path).is_absolute()) {
                    return Err(invalid("expected a path or dir:// and an absolute path"));
                }
                SinkLocation::Dir(path.into())
            }
            SinkKind::Cloud => SinkLocation::Cloud,
        })
    }
}

/// A bucket, account, container, or prefix segment: ASCII letters, digits,
/// `-`, `_`, and `.`, but not `.` or `..`.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Compare {
    #[serde(default)]
    pub ignore: Vec<IgnoreRule>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Redact {
    /// JSON paths in request and response bodies.
    #[serde(default)]
    pub fields: Vec<JsonPath>,
    /// Environment variables with no secret whose values are stored and
    /// replayed as they are, because a library branches on them (a region).
    #[serde(default)]
    pub keep_env: Vec<String>,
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

/// One `[compare] ignore` entry: a JSON path in the response body, or
/// `header:<name>`.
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

/// A JSON path subset: `$`, then `.name`, `..name` (any depth), `[n]`, or
/// `[*]`.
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

    /// The field name of the last segment, if it is a field.
    pub fn last_field(&self) -> Option<&str> {
        match self.segments.last() {
            Some(Segment::Field(name) | Segment::AnyDepth(name)) => Some(name),
            _ => None,
        }
    }

    /// Calls `visit` on every value the path selects in `root`.
    pub fn visit_mut(
        &self,
        root: &mut serde_json::Value,
        visit: &mut dyn FnMut(&mut serde_json::Value),
    ) {
        visit_segments(root, &self.segments, visit);
    }

    /// Removes every value the path selects in `root`.
    pub fn remove(&self, root: &mut serde_json::Value) {
        let Some((last, parents)) = self.segments.split_last() else {
            return;
        };
        let mut remove_last = |parent: &mut serde_json::Value| match (last, parent) {
            (Segment::Field(name), serde_json::Value::Object(map)) => {
                map.remove(name);
            }
            (Segment::AnyDepth(name), value) => remove_any_depth(value, name),
            (Segment::Index(index), serde_json::Value::Array(items)) if *index < items.len() => {
                items.remove(*index);
            }
            (Segment::AllItems, serde_json::Value::Array(items)) => items.clear(),
            _ => {}
        };
        if parents.is_empty() {
            remove_last(root);
        } else {
            visit_segments(root, parents, &mut remove_last);
        }
    }
}

fn visit_segments(
    value: &mut serde_json::Value,
    segments: &[Segment],
    visit: &mut dyn FnMut(&mut serde_json::Value),
) {
    use serde_json::Value;
    let Some((first, rest)) = segments.split_first() else {
        visit(value);
        return;
    };
    match (first, value) {
        (Segment::Field(name), Value::Object(map)) => {
            if let Some(child) = map.get_mut(name) {
                visit_segments(child, rest, visit);
            }
        }
        (Segment::Index(index), Value::Array(items)) => {
            if let Some(child) = items.get_mut(*index) {
                visit_segments(child, rest, visit);
            }
        }
        (Segment::AllItems, Value::Array(items)) => {
            for child in items {
                visit_segments(child, rest, visit);
            }
        }
        (Segment::AnyDepth(name), value) => visit_any_depth(value, name, rest, visit),
        _ => {}
    }
}

fn visit_any_depth(
    value: &mut serde_json::Value,
    name: &str,
    rest: &[Segment],
    visit: &mut dyn FnMut(&mut serde_json::Value),
) {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if key == name {
                    visit_segments(child, rest, visit);
                } else {
                    visit_any_depth(child, name, rest, visit);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                visit_any_depth(child, name, rest, visit);
            }
        }
        _ => {}
    }
}

fn remove_any_depth(value: &mut serde_json::Value, name: &str) {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            map.remove(name);
            for child in map.values_mut() {
                remove_any_depth(child, name);
            }
        }
        Value::Array(items) => {
            for child in items {
                remove_any_depth(child, name);
            }
        }
        _ => {}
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
        if let Some(after) = rest.strip_prefix("..") {
            let (name, tail) = take_name(after)?;
            segments.push(Segment::AnyDepth(name));
            rest = tail;
        } else if let Some(after) = rest.strip_prefix('.') {
            let (name, tail) = take_name(after)?;
            segments.push(Segment::Field(name));
            rest = tail;
        } else if let Some(after) = rest.strip_prefix('[') {
            let (inside, tail) = after.split_once(']').ok_or("has an unclosed [")?;
            segments.push(if inside == "*" {
                Segment::AllItems
            } else {
                Segment::Index(inside.parse().map_err(|_| "has a bad index")?)
            });
            rest = tail;
        } else {
            return Err(format!("unexpected text {rest:?}"));
        }
    }
    if segments.is_empty() {
        return Err("selects the whole document".into());
    }
    Ok(segments)
}

fn take_name(text: &str) -> Result<(String, &str), String> {
    let end = text.find(['.', '[']).unwrap_or(text.len());
    let name = &text[..end];
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.is_empty() || !name.chars().all(valid) {
        return Err(format!("bad field name {name:?}"));
    }
    Ok((name.to_owned(), &text[end..]))
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("{path} is not valid: {source}")]
    Parse {
        path: String,
        source: toml::de::Error,
    },
    #[error("{0}")]
    Invalid(String),
}

impl Config {
    pub fn parse(text: &str, path: &str) -> Result<Config, ConfigError> {
        let config: Config = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })?;
        config.app.start_argv()?;
        if let Some(sink) = &config.sink {
            sink.location()?;
        }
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
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(inner) => word.push(inner),
                        None => return Err(ConfigError::Invalid("unclosed ' in command".into())),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => word.extend(chars.next()),
                        Some(inner) => word.push(inner),
                        None => return Err(ConfigError::Invalid("unclosed \" in command".into())),
                    }
                }
            }
            '\\' => {
                in_word = true;
                word.extend(chars.next());
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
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
kind = "s3"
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
    fn sink_urls_parse_and_bad_ones_are_rejected() {
        let sink = |kind, url: &str| Sink {
            kind,
            url: url.into(),
            endpoint: None,
            region: None,
        };
        let azure = sink(SinkKind::Azure, "azure://acct/caps/a/b/");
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
        assert_eq!(sink(SinkKind::Gcs, "gs://b").location().unwrap(), gcs);
        let absolute = if cfg!(windows) {
            "C:\\var\\caps"
        } else {
            "/var/caps"
        };
        let dir = sink(SinkKind::Dir, &format!("dir://{absolute}"))
            .location()
            .unwrap();
        assert_eq!(dir, SinkLocation::Dir(absolute.into()));
        let relative = sink(SinkKind::Dir, "caps").location().unwrap();
        assert_eq!(relative, SinkLocation::Dir("caps".into()));
        for (kind, url) in [
            (SinkKind::S3, "gs://b/p"),
            (SinkKind::S3, "s3:///p"),
            (SinkKind::S3, "s3://b/../x"),
            (SinkKind::Gcs, "gs://b?x/p"),
            (SinkKind::Azure, "azure://acct"),
            (SinkKind::Dir, "dir://relative"),
            (SinkKind::Dir, ""),
        ] {
            assert!(sink(kind, url).location().is_err(), "{url}");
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
    }

    #[test]
    fn shell_split_handles_quotes() {
        let argv = shell_split(r#"node "dist/my server.js" --name='a b' c\ d"#).unwrap();
        assert_eq!(argv, ["node", "dist/my server.js", "--name=a b", "c d"]);
        assert!(shell_split("node 'open").is_err());
    }
}
