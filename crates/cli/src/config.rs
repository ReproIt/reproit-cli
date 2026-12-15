//! `.reproit/config.toml`: how to start the app, where the proxies listen, where captures go.
//! Every value is checked at load, so a bad file stops the command before any process starts.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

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
    pub redact: Redact,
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
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SinkKind {
    #[default]
    Local,
    S3,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Sink {
    pub kind: SinkKind,
    pub path: String,
    pub bucket: Option<String>,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub prefix: Option<String>,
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
        }
    }
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Redact {
    pub headers: Vec<String>,
    pub fields: Vec<String>,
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
        ] {
            if !is_env_name(value) {
                bail!("{name} = {value:?} is not an environment variable name");
            }
        }
        for (name, ms) in [
            ("[app] ready_timeout_ms", self.app.ready_timeout_ms),
            ("[app] request_timeout_ms", self.app.request_timeout_ms),
        ] {
            if ms == 0 || ms > MAX_TIMEOUT_MS {
                bail!("{name} = {ms} must be 1 to {MAX_TIMEOUT_MS}");
            }
        }
        for (name, addr) in self.proxy.addresses() {
            addr.parse::<SocketAddr>()
                .with_context(|| format!("[proxy] {name} = {addr:?} is not an ip:port"))?;
        }
        self.validate_sink()
    }

    fn validate_sink(&self) -> Result<()> {
        let sink = &self.sink;
        match sink.kind {
            SinkKind::Local => {
                if sink.path.is_empty() {
                    bail!("[sink] path is empty");
                }
                if sink.bucket.is_some() || sink.endpoint.is_some() || sink.region.is_some() {
                    bail!("[sink] bucket, endpoint, and region need kind = \"s3\"");
                }
            }
            SinkKind::S3 => {
                if sink.bucket.as_deref().is_none_or(str::is_empty) {
                    bail!("[sink] kind = \"s3\" needs a bucket");
                }
                if let Some(endpoint) = &sink.endpoint
                    && !endpoint.starts_with("http://")
                    && !endpoint.starts_with("https://")
                {
                    bail!("[sink] endpoint {endpoint:?} must start with http:// or https://");
                }
            }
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
