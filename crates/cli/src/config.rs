//! `.reproit/config.toml`: how to start the app, where the proxies listen, where captures go.
//! Every value is checked at load, so a bad file stops the command before any process starts.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use reproit_engine::Target;
use serde::Deserialize;

/// The folder that holds the config, the key, the CA, and the kept checks.
pub const DIR: &str = ".reproit";
pub const FILE: &str = "config.toml";

/// The longest timeout a config may set. A longer wait almost always means a typo.
const MAX_TIMEOUT_MS: u64 = 600_000;
const MAX_IDLE_SECS: u64 = 604_800; // One week: a longer idle time is almost surely a typo.

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub app: App,
    pub env: EnvNames,
    pub proxy: Proxy,
    pub sink: Sink,
    pub store: Quota,
    pub redact: Redact,
    pub notify: Notify,
    pub record: Record,
    pub trace: Trace,
    pub check: crate::behavior::Check,
}

/// Record mode.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Record {
    /// Seconds in which a second failure of the same shape (method, path, status, error kind,
    /// and capture reason) writes no capture, so that an outage writes one capture per shape
    /// and not one per request. 0 writes every failure.
    pub cooldown_secs: u64,
    /// Request paths (exact, without the query) that open no op and write no capture, so that
    /// health probes never make concurrent calls ambiguous. An empty list turns this off.
    pub ignore_paths: Vec<String>,
    /// Seconds in which a route (method and path) writes at most one sampled success capture,
    /// with the response the app sent, for behavior checks. 0 turns sampling off.
    pub sample_success_cooldown_secs: u64,
    /// Seconds the HTTP proxy waits for an upstream to connect, take, and start to answer a
    /// request. Then the app gets a 504, so a hung upstream never stalls app traffic.
    pub upstream_timeout_secs: u64,
}

impl Default for Record {
    fn default() -> Self {
        let paths = ["/health", "/healthz", "/ready", "/readyz", "/livez", "/metrics"];
        let ignore_paths = paths.map(str::to_owned).to_vec();
        Self {
            cooldown_secs: 60,
            ignore_paths,
            sample_success_cooldown_secs: 0,
            upstream_timeout_secs: 30,
        }
    }
}

/// Multi-service traces. See "Traces, jobs, and forced captures" in docs/protocol.md.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Trace {
    /// The service name in captures. Default: the name of the project folder.
    pub service: Option<String>,
    /// `host` or `host:port` of the services that this app calls and that record too. Calls to
    /// them carry the trace headers. The shim gets them in `REPROIT_INTERNAL_HOSTS`.
    pub internal_hosts: Vec<String>,
}

const MAX_IGNORE_PATHS: usize = 64;
const MAX_IGNORE_PATH_BYTES: usize = 256;

/// The longest `[notify]` and `[record] cooldown_secs`: one week.
const MAX_COOLDOWN_SECS: u64 = 604_800;

/// A service name: 1 to 64 characters of `[A-Za-z0-9_.-]`.
#[must_use]
pub fn is_service_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

impl Config {
    /// The service name for captures: `[trace] service`, else the project folder name.
    #[must_use]
    pub fn service_name(&self, root: &Path) -> Option<String> {
        let folder = root.file_name().map(|n| n.to_string_lossy().into_owned());
        self.trace.service.clone().or(folder).filter(|n| is_service_name(n))
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct App {
    /// The app argv. Empty until the user sets it, which only replay needs.
    pub command: Vec<String>,
    pub port_env: String,
    pub ready_timeout_ms: u64,
    pub request_timeout_ms: u64,
}

impl Default for App {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            port_env: "PORT".into(),
            ready_timeout_ms: 30_000,
            request_timeout_ms: 30_000,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct EnvNames {
    pub database: String,
    pub redis: String,
    pub mysql: String,
    pub mongodb: String,
}

impl Default for EnvNames {
    fn default() -> Self {
        Self {
            database: "DATABASE_URL".into(),
            redis: "REDIS_URL".into(),
            mysql: "MYSQL_URL".into(),
            mongodb: "MONGODB_URL".into(),
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Proxy {
    pub control: String,
    pub http: String,
    pub postgres: String,
    pub redis: String,
    pub mysql: String,
    pub mongodb: String,
    pub no_proxy: String,
    /// A PEM file of extra CA certificates for TLS to the real Postgres, Redis, and MySQL servers,
    /// relative to the project root. For a private CA. The system roots are always trusted.
    pub upstream_ca: Option<String>,
    /// Seconds with no byte in either direction before a connection closes. Frees half-open sockets.
    pub idle_timeout_secs: u64,
}

impl Default for Proxy {
    fn default() -> Self {
        Self {
            control: "127.0.0.1:7410".into(),
            http: "127.0.0.1:7411".into(),
            postgres: "127.0.0.1:7412".into(),
            redis: "127.0.0.1:7413".into(),
            mysql: "127.0.0.1:7414".into(),
            mongodb: "127.0.0.1:7415".into(),
            no_proxy: String::new(),
            upstream_ca: None,
            idle_timeout_secs: 300,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SinkKind {
    #[default]
    Local,
    S3,
    Cloud,
}

/// The default Repro It Cloud URL and the variable that holds the org API key.
pub const CLOUD_URL: &str = "https://cloud.reproit.com";
pub const CLOUD_KEY_ENV: &str = "REPROIT_API_KEY";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Sink {
    pub kind: SinkKind,
    pub path: String,
    pub bucket: Option<String>,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub prefix: Option<String>,
    /// Repro It Cloud: `kind = "cloud"`, and `reproit check --report` with any kind.
    pub cloud_url: String,
    pub api_key_env: String,
}

impl Default for Sink {
    fn default() -> Self {
        Self {
            kind: SinkKind::Local,
            path: format!("{DIR}/captures"),
            bucket: None,
            endpoint: None,
            region: None,
            prefix: None,
            cloud_url: CLOUD_URL.into(),
            api_key_env: CLOUD_KEY_ENV.into(),
        }
    }
}

/// `[store]`: the size quota of the local capture folder and the Cloud cache.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Quota {
    pub max_bytes: u64,
}

impl Default for Quota {
    fn default() -> Self {
        Self { max_bytes: 512 << 20 }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Redact {
    pub headers: Vec<String>,
    pub fields: Vec<String>,
    /// Redact the inbound request too. Off only for apps that replay needs to authenticate.
    pub inbound: bool,
}

impl Default for Redact {
    fn default() -> Self {
        Self { headers: Vec::new(), fields: Vec::new(), inbound: true }
    }
}

/// Failure notices. Secrets (keys, tokens, the Slack webhook URL) are named by env variable.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Notify {
    /// Seconds in which a second failure of the same kind sends no notice.
    pub cooldown_secs: Option<u64>,
    pub slack_webhook_env: Option<String>,
    pub linear: Option<Linear>,
    pub jira: Option<Jira>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Linear {
    pub api_key_env: String,
    pub team_id: String,
    /// Default `https://api.linear.app/graphql`. Tests point it at a local server.
    pub url: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Jira {
    pub url: String,
    pub project: String,
    pub email: String,
    pub token_env: String,
}

/// Plain `http` is allowed only to a loopback host (tests and local relays), because notices
/// carry tokens. The host comes from a real URL parse, so `http://localhost:1@10.0.0.1/` is
/// judged by `10.0.0.1`. Userinfo is refused for every scheme, since it hides the real host and
/// puts a secret in the URL. The message does not hold the URL, which can be secret.
fn check_url(field: &str, text: &str) -> Result<()> {
    let parsed = url::Url::parse(text).ok();
    let valid = parsed.as_ref().is_some_and(|u| {
        let userinfo = !u.username().is_empty() || u.password().is_some();
        let tls = u.scheme() == "https";
        let local = u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost"));
        !userinfo && (tls || local)
    });
    if !valid {
        bail!(
            "{field} must start with https:// and hold no user name or password \
             (http:// only for 127.0.0.1 or localhost)"
        );
    }
    Ok(())
}

impl Notify {
    /// The notice targets, secrets read through `env`. Load checks them with a stand-in `env`.
    /// # Errors
    /// A name or URL is not valid, or a named variable is not set.
    pub fn targets(&self, env: impl Fn(&str) -> Option<String>) -> Result<Vec<Target>> {
        let secret = |name: &str| {
            if !is_env_name(name) {
                bail!("[notify] {name:?} is not an environment variable name");
            }
            env(name).filter(|v| !v.is_empty()).with_context(|| format!("[notify] needs ${name}"))
        };
        let mut targets = Vec::new();
        if let Some(name) = &self.slack_webhook_env {
            let webhook = secret(name)?;
            check_url(&format!("${name}"), &webhook)?;
            targets.push(Target::Slack { webhook });
        }
        if let Some(Linear { api_key_env, team_id: team, url }) = &self.linear {
            let url = url.clone().unwrap_or_else(|| "https://api.linear.app/graphql".into());
            check_url("[notify.linear] url", &url)?;
            let team_id = team.clone();
            targets.push(Target::Linear { url, api_key: secret(api_key_env)?, team_id });
        }
        if let Some(Jira { url, project, email, token_env }) = &self.jira {
            check_url("[notify.jira] url", url)?;
            let (url, project, email) = (url.clone(), project.clone(), email.clone());
            targets.push(Target::Jira { url, project, email, token: secret(token_env)? });
        }
        Ok(targets)
    }
}

impl Config {
    /// # Errors
    /// The text is not valid TOML, has an unknown key, or a value is out of range.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text).context("invalid .reproit/config.toml")?;
        config.validate()?;
        Ok(config)
    }

    /// # Errors
    /// The file cannot be read or is not valid.
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(DIR).join(FILE);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let config = Self::parse(&text).with_context(|| format!("in {}", path.display()))?;
        if let Some(ca) = &config.proxy.upstream_ca
            && !root.join(ca).is_file()
        {
            bail!("[proxy] upstream_ca = {ca:?} is not a file under {}", root.display());
        }
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.app.command.iter().any(String::is_empty) {
            bail!("[app] command has an empty argument");
        }
        for (name, value) in [
            ("[app] port_env", &self.app.port_env),
            ("[env] database", &self.env.database),
            ("[env] redis", &self.env.redis),
            ("[env] mysql", &self.env.mysql),
            ("[env] mongodb", &self.env.mongodb),
            ("[sink] api_key_env", &self.sink.api_key_env),
        ] {
            if !is_env_name(value) {
                bail!("{name} = {value:?} is not an environment variable name");
            }
        }
        for (name, n, max) in [
            ("[app] ready_timeout_ms", self.app.ready_timeout_ms, MAX_TIMEOUT_MS),
            ("[app] request_timeout_ms", self.app.request_timeout_ms, MAX_TIMEOUT_MS),
            ("[proxy] idle_timeout_secs", self.proxy.idle_timeout_secs, MAX_IDLE_SECS),
            // One hour: a longer wait for an answer is almost surely a typo.
            ("[record] upstream_timeout_secs", self.record.upstream_timeout_secs, 3600),
        ] {
            if n == 0 || n > max {
                bail!("{name} = {n} must be 1 to {max}");
            }
        }
        for (name, addr) in self.proxy.addresses() {
            addr.parse::<SocketAddr>()
                .with_context(|| format!("[proxy] {name} = {addr:?} is not an ip:port"))?;
        }
        self.validate_sink()?;
        ensure!(self.store.max_bytes >= 1 << 20, "[store] max_bytes must be at least 1048576");
        if let Some(name) = self.trace.service.as_ref().filter(|n| !is_service_name(n)) {
            bail!("[trace] service = {name:?} must be 1 to 64 of A-Z a-z 0-9 _ . -");
        }
        let bad_host = |h: &&String| h.is_empty() || h.contains([',', ' ', '/']);
        if let Some(host) = self.trace.internal_hosts.iter().find(bad_host) {
            bail!("[trace] internal_hosts entry {host:?} is not a host or host:port");
        }
        if self.notify.cooldown_secs.is_some_and(|s| s > MAX_COOLDOWN_SECS) {
            bail!("[notify] cooldown_secs must be at most {MAX_COOLDOWN_SECS}");
        }
        if self.record.cooldown_secs > MAX_COOLDOWN_SECS {
            bail!("[record] cooldown_secs must be at most {MAX_COOLDOWN_SECS}");
        }
        if self.record.sample_success_cooldown_secs > MAX_COOLDOWN_SECS {
            bail!("[record] sample_success_cooldown_secs must be at most {MAX_COOLDOWN_SECS}");
        }
        self.validate_ignore_paths()?;
        self.check.validate()?;
        self.notify.targets(|_| Some("https://stand-in".to_owned())).map(drop)
    }

    fn validate_ignore_paths(&self) -> Result<()> {
        let paths = &self.record.ignore_paths;
        ensure!(
            paths.len() <= MAX_IGNORE_PATHS,
            "[record] ignore_paths has over {MAX_IGNORE_PATHS} entries"
        );
        let bad = |p: &&String| {
            !p.starts_with('/')
                || p.len() > MAX_IGNORE_PATH_BYTES
                || p.contains(['?', '#'])
                || p.contains(char::is_whitespace)
        };
        if let Some(path) = paths.iter().find(bad) {
            bail!(
                "[record] ignore_paths entry {path:?} must start with /, have no ? # or space, \
                 and be at most {MAX_IGNORE_PATH_BYTES} bytes"
            );
        }
        Ok(())
    }

    fn validate_sink(&self) -> Result<()> {
        let sink = &self.sink;
        check_url("[sink] cloud_url", &sink.cloud_url)?;
        if sink.kind == SinkKind::Local && sink.path.is_empty() {
            bail!("[sink] path is empty");
        }
        let s3_only = sink.bucket.is_some() || sink.endpoint.is_some() || sink.region.is_some();
        if sink.kind != SinkKind::S3 && s3_only {
            bail!("[sink] bucket, endpoint, and region need kind = \"s3\"");
        }
        if sink.kind == SinkKind::S3 && sink.bucket.as_deref().is_none_or(str::is_empty) {
            bail!("[sink] kind = \"s3\" needs a bucket");
        }
        if let Some(endpoint) = &sink.endpoint
            && !endpoint.starts_with("http://")
            && !endpoint.starts_with("https://")
        {
            bail!("[sink] endpoint {endpoint:?} must start with http:// or https://");
        }
        Ok(())
    }
}

impl Proxy {
    #[must_use]
    pub fn addresses(&self) -> [(&'static str, &str); 6] {
        [
            ("control", &self.control),
            ("http", &self.http),
            ("postgres", &self.postgres),
            ("redis", &self.redis),
            ("mysql", &self.mysql),
            ("mongodb", &self.mongodb),
        ]
    }
}

fn is_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The project root: the nearest folder at or above `start` that holds `.reproit/config.toml`.
#[must_use]
pub fn find_root(start: &Path) -> Option<PathBuf> {
    start.ancestors().find(|dir| dir.join(DIR).join(FILE).is_file()).map(Path::to_path_buf)
}

/// The project root from the current folder, or an error that says how to make one.
///
/// # Errors
/// No folder at or above the current one has a config.
pub fn root_from_cwd() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("cannot read the current folder")?;
    find_root(&cwd).with_context(|| {
        format!("no {DIR}/{FILE} in {} or a parent folder (run `reproit init`)", cwd.display())
    })
}
