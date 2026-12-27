//! `.reproit/config.toml`: how to start the app, where the proxies listen, where captures go.
//! Every value is checked at load, so a bad file stops the command before any process starts.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

mod notify;
mod trace;
use notify::check_url;
pub use notify::{Jira, Linear, Notify};
pub use trace::Trace;

/// The folder that holds the config, the key, the CA, and the kept checks.
pub const DIR: &str = ".reproit";
pub const FILE: &str = "config.toml";

/// The longest timeout a config may set. A longer wait almost always means a typo.
const MAX_TIMEOUT_MS: u64 = 600_000;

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
        Self {
            cooldown_secs: 60,
            ignore_paths: paths.map(str::to_owned).to_vec(),
            sample_success_cooldown_secs: 0,
            upstream_timeout_secs: 30,
        }
    }
}

const MAX_IGNORE_PATHS: usize = 64;
const MAX_IGNORE_PATH_BYTES: usize = 256;

/// The longest idle time and cooldown: one week. A longer one is almost surely a typo.
const MAX_WEEK_SECS: u64 = 604_800;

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
    /// `reproit <id> --debug`: the app gets the terminal. Never read from the file.
    #[serde(skip)]
    pub debug: bool,
}

impl Default for App {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            port_env: "PORT".into(),
            ready_timeout_ms: 30_000,
            request_timeout_ms: 30_000,
            debug: false,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct EnvNames {
    pub database: String,
    pub redis: String,
    pub mysql: String,
    pub mssql: String,
    pub mongodb: String,
    pub nats: String,
    pub amqp: String,
    pub kafka: String,
}

impl Default for EnvNames {
    fn default() -> Self {
        Self {
            database: "DATABASE_URL".into(),
            redis: "REDIS_URL".into(),
            mysql: "MYSQL_URL".into(),
            mssql: "MSSQL_URL".into(),
            mongodb: "MONGODB_URL".into(),
            nats: "NATS_URL".into(),
            amqp: "AMQP_URL".into(),
            kafka: "KAFKA_BROKERS".into(),
        }
    }
}

impl EnvNames {
    /// True when `variable` holds the URL of one of the proxies.
    #[must_use]
    pub fn contains(&self, variable: &str) -> bool {
        const PROXIES: [&str; 8] =
            ["postgres", "redis", "mysql", "mssql", "mongodb", "nats", "amqp", "kafka"];
        PROXIES.iter().any(|proxy| self.of(proxy) == Some(variable))
    }

    /// The variable that holds the upstream URL of the proxy `name`. HTTP has none.
    #[must_use]
    pub fn of(&self, name: &str) -> Option<&str> {
        Some(match name {
            "postgres" => &self.database,
            "redis" => &self.redis,
            "mysql" => &self.mysql,
            "mssql" => &self.mssql,
            "mongodb" => &self.mongodb,
            "nats" => &self.nats,
            "amqp" => &self.amqp,
            "kafka" => &self.kafka,
            _ => return None,
        })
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
    pub mssql: String,
    pub mongodb: String,
    pub nats: String,
    pub amqp: String,
    pub kafka: String,
    pub no_proxy: String,
    /// A PEM file of extra CA certificates for TLS to the real servers,
    /// relative to the project root. For a private CA. The system roots are always trusted.
    pub upstream_ca: Option<String>,
    /// TLS to the real Postgres server. Unset follows the URL, then `PGSSLMODE`. For a platform
    /// URL that says nothing of TLS and cannot change.
    pub postgres_tls: Option<PostgresTls>,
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
            mssql: "127.0.0.1:7419".into(),
            mongodb: "127.0.0.1:7415".into(),
            nats: "127.0.0.1:7416".into(),
            amqp: "127.0.0.1:7417".into(),
            kafka: "127.0.0.1:7418".into(),
            no_proxy: String::new(),
            upstream_ca: None,
            postgres_tls: None,
            idle_timeout_secs: 300,
        }
    }
}

/// The libpq `sslmode` values that differ on the upstream leg.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PostgresTls {
    Require,
    /// TLS when the server offers it, else plaintext.
    Prefer,
    Off,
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

/// `[store]`: the size quota of the local capture folder and the Cloud cache, and where the
/// cache is.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Quota {
    pub max_bytes: u64,
    /// The folder of the Cloud cache and the temporary CA bundle, relative to the project root or
    /// absolute. For a read-only root filesystem. Unset is `.reproit/cache`.
    pub cache_dir: Option<String>,
}

impl Default for Quota {
    fn default() -> Self {
        Self { max_bytes: 512 << 20, cache_dir: None }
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
            ("[env] mssql", &self.env.mssql),
            ("[env] mongodb", &self.env.mongodb),
            ("[env] nats", &self.env.nats),
            ("[env] amqp", &self.env.amqp),
            ("[env] kafka", &self.env.kafka),
            ("[sink] api_key_env", &self.sink.api_key_env),
        ] {
            ensure!(is_env_name(value), "{name} = {value:?} is not an environment variable name");
        }
        for (name, n, max) in [
            ("[app] ready_timeout_ms", self.app.ready_timeout_ms, MAX_TIMEOUT_MS),
            ("[app] request_timeout_ms", self.app.request_timeout_ms, MAX_TIMEOUT_MS),
            ("[proxy] idle_timeout_secs", self.proxy.idle_timeout_secs, MAX_WEEK_SECS),
            // One hour: a longer wait for an answer is almost surely a typo.
            ("[record] upstream_timeout_secs", self.record.upstream_timeout_secs, 3600),
        ] {
            ensure!((1..=max).contains(&n), "{name} = {n} must be 1 to {max}");
        }
        for (name, addr) in self.proxy.addresses() {
            let parsed = addr
                .parse::<SocketAddr>()
                .with_context(|| format!("[proxy] {name} = {addr:?} is not an ip:port"))?;
            ensure!(
                name != "control" || parsed.ip().is_loopback(),
                "[proxy] control = {addr:?} must be a loopback address such as 127.0.0.1:7410, \
                 because the control socket has no authentication"
            );
        }
        self.validate_sink()?;
        ensure!(self.store.max_bytes >= 1 << 20, "[store] max_bytes must be at least 1048576");
        ensure!(self.store.cache_dir.as_deref() != Some(""), "[store] cache_dir is empty");
        self.trace.validate()?;
        for (name, secs) in [
            ("[notify] cooldown_secs", self.notify.cooldown_secs.unwrap_or(0)),
            ("[record] cooldown_secs", self.record.cooldown_secs),
            ("[record] sample_success_cooldown_secs", self.record.sample_success_cooldown_secs),
        ] {
            ensure!(secs <= MAX_WEEK_SECS, "{name} must be at most {MAX_WEEK_SECS}");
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
        ensure!(sink.kind != SinkKind::Local || !sink.path.is_empty(), "[sink] path is empty");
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
    pub fn addresses(&self) -> [(&'static str, &str); 10] {
        [
            ("control", &self.control),
            ("http", &self.http),
            ("postgres", &self.postgres),
            ("redis", &self.redis),
            ("mysql", &self.mysql),
            ("mssql", &self.mssql),
            ("mongodb", &self.mongodb),
            ("nats", &self.nats),
            ("amqp", &self.amqp),
            ("kafka", &self.kafka),
        ]
    }
}

pub(super) fn is_env_name(name: &str) -> bool {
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
