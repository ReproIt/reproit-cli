//! One loaded project: its root, config, key, capture store, and kept checks.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, ensure};
use reproit_engine::{
    Cipher, CipherError, Cloud, CloudSink, Redactor, S3Config, S3Sink, Sink, Store,
};
use reproit_proxy::Ca;
use reproit_record::{Capture, CaptureId};

use crate::config::{self, Config, DIR, SinkKind};
use crate::init::{CA_BUNDLE, CA_CERT, CA_KEY, bundle_text};
use crate::key;

const CHECKS: &str = "checks";
const RECORD_SOURCE: &str = "record-source";
/// What to do about a failed write, mostly on a read-only root filesystem.
const WRITABLE_HINT: &str = "set `[store] cache_dir` to a writable folder";

pub struct Project {
    pub root: PathBuf,
    pub config: Config,
    pub store: Arc<Store>,
    cipher: Cipher,
    temp_ca: Mutex<Option<TempCa>>,
    /// The project replays an exported file, which needs no key and no sink.
    pub portable: bool,
    _scratch: Option<Scratch>,
}

/// The cache folder of a replay with no config, which is removed on drop. Only this user can read
/// it, because the app loads files from it.
struct Scratch(PathBuf);

impl Scratch {
    fn make() -> Result<Self> {
        let mut bytes = [0u8; 8];
        reproit_engine::os_random(&mut bytes);
        let name = format!("reproit-{:016x}", u64::from_le_bytes(bytes));
        let path = std::env::temp_dir().join(name);
        let dir = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let dir = {
            let mut private = dir;
            std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
            private
        };
        dir.create(&path).with_context(|| format!("cannot make {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A CA made for one process, with its bundle file, which is removed on drop.
struct TempCa {
    ca: Arc<Ca>,
    bundle: PathBuf,
}

impl Drop for TempCa {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.bundle);
    }
}

impl Project {
    /// Finds the root from the current folder and loads everything.
    ///
    /// # Errors
    /// No config, a bad config, no key, or bad sink settings.
    pub fn open() -> Result<Self> {
        Self::at(config::root_from_cwd()?)
    }

    /// # Errors
    /// See [`Project::open`].
    pub fn at(root: PathBuf) -> Result<Self> {
        let config = Config::load(&root)?;
        set_timeouts(&config);
        let sink = sink(&root, &config, &redactor(&config))?;
        let cipher = key::cipher(&root)?;
        let store =
            Arc::new(Store::new(sink, cipher.clone()).with_max_bytes(config.store.max_bytes));
        let temp_ca = Mutex::new(None);
        Ok(Self { root, config, store, cipher, temp_ca, portable: false, _scratch: None })
    }

    /// The project at `root` (default: from the current folder) for the replay of an exported
    /// file. It reads no key and no login of a sink, and it works with no config.
    ///
    /// # Errors
    /// The config is not valid, or the cache folder cannot be made.
    pub fn portable(root: Option<PathBuf>) -> Result<Self> {
        let cwd = std::env::current_dir().context("cannot read the current folder")?;
        let (root, config, scratch) = if let Some(root) = root.or_else(|| config::find_root(&cwd)) {
            let config = Config::load(&root)?;
            (root, config, None)
        } else {
            let (mut config, scratch) = (Config::default(), Scratch::make()?);
            config.store.cache_dir = Some(scratch.0.to_string_lossy().into_owned());
            (cwd, config, Some(scratch))
        };
        set_timeouts(&config);
        let cipher = Cipher::generate();
        let sink = Sink::Local { dir: cache_dir(&root, &config).join("unused") };
        let store = Arc::new(Store::new(sink, cipher.clone()));
        let temp_ca = Mutex::new(None);
        Ok(Self { root, config, store, cipher, temp_ca, portable: true, _scratch: scratch })
    }

    /// For `reproit <id> --debug` (`Some`): a paused breakpoint must not end the replay, so no
    /// time limit applies, and `argv` (when not empty) replaces `[app] command`.
    pub fn debug(&mut self, argv: Option<Vec<String>>) {
        let Some(argv) = argv else { return };
        let app = &mut self.config.app;
        (app.debug, app.ready_timeout_ms, app.request_timeout_ms) = (true, u64::MAX, u64::MAX);
        if !argv.is_empty() {
            app.command = argv;
        }
        reproit_proxy::set_idle_timeout_ms(u64::MAX);
    }

    #[must_use]
    pub fn redactor(&self) -> Redactor {
        redactor(&self.config)
    }

    /// The Repro It Cloud client from `[sink] cloud_url` and the API key variable.
    ///
    /// # Errors
    /// The API key variable is not set.
    pub fn cloud(&self) -> Result<Cloud> {
        cloud(&self.config)
    }

    fn dir(&self) -> PathBuf {
        self.root.join(DIR)
    }

    /// Where the structure of the latest replay is. Git ignores the cache folder.
    #[must_use]
    pub fn last_replay_path(&self) -> PathBuf {
        cache_dir(&self.root, &self.config).join("last-replay.json")
    }

    /// The interception CA, when `reproit init` made one.
    ///
    /// # Errors
    /// The CA files exist but do not load.
    pub fn ca(&self) -> Result<Option<Arc<Ca>>> {
        let (cert, key) = (self.dir().join(CA_CERT), self.dir().join(CA_KEY));
        if !cert.is_file() || !key.is_file() {
            return Ok(None);
        }
        let ca = Ca::from_pem(&std::fs::read_to_string(cert)?, &std::fs::read_to_string(key)?)
            .map_err(|err| anyhow!("cannot load the CA in {DIR}: {err}"))?;
        Ok(Some(Arc::new(ca)))
    }

    /// The CA for HTTPS interception and the bundle file for the app, when `reproit init` made a
    /// CA. A checkout or an image has `ca.pem` but not the git-ignored `ca.key`: then this
    /// process uses a CA of its own, and the app gets it in a bundle in the cache folder.
    ///
    /// # Errors
    /// The CA files exist but do not load, or the temporary bundle cannot be written.
    pub fn interception(&self) -> Result<Option<(Arc<Ca>, Option<PathBuf>)>> {
        if let Some(ca) = self.ca()? {
            let bundle = self.dir().join(CA_BUNDLE);
            return Ok(Some((ca, bundle.is_file().then_some(bundle))));
        }
        let lost_key = self.dir().join(CA_CERT).is_file();
        if !lost_key && !self.portable {
            return Ok(None);
        }
        let mut temp = self.temp_ca.lock().map_err(|_| anyhow!("CA lock poisoned"))?;
        if temp.is_none() {
            let made = Ca::generate().map_err(|err| anyhow!("cannot make a CA: {err}"))?;
            let ca = Ca::from_pem(&made.cert_pem, &made.key_pem)
                .map_err(|err| anyhow!("cannot load the new CA: {err}"))?;
            let cache = cache_dir(&self.root, &self.config);
            let bundle = cache.join(format!("ca-bundle-{}.pem", std::process::id()));
            write_new(&bundle, bundle_text(&made.cert_pem)?.as_bytes())?;
            if lost_key {
                eprintln!(
                    "reproit: {DIR}/{CA_KEY} is missing (git ignores it), so HTTPS interception \
                     uses a CA made for this run. The app trusts it through NODE_EXTRA_CA_CERTS, \
                     SSL_CERT_FILE, and REQUESTS_CA_BUNDLE."
                );
            }
            *temp = Some(TempCa { ca: Arc::new(ca), bundle });
        }
        Ok(temp.as_ref().map(|t| (Arc::clone(&t.ca), Some(t.bundle.clone()))))
    }

    #[must_use]
    pub fn check_path(&self, id: &CaptureId) -> PathBuf {
        self.checks_dir().join(format!("{id}.cap"))
    }

    /// The IDs of kept checks, sorted.
    ///
    /// # Errors
    /// The folder cannot be read or holds a `.cap` file with a bad name.
    pub fn check_ids(&self) -> Result<Vec<CaptureId>> {
        let mut ids = Vec::new();
        for entry in dir_entries(&self.checks_dir())? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".cap") {
                ids.push(parse_id(stem)?);
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// # Errors
    /// The file is missing, does not open with the key, or is not a valid capture.
    pub fn load_check(&self, id: &CaptureId) -> Result<Capture> {
        self.read_sealed(&self.check_path(id))
    }

    /// Reads a capture file sealed with this project's key.
    ///
    /// # Errors
    /// The file is missing, does not open with the key, or is not a valid capture.
    pub fn read_sealed(&self, path: &Path) -> Result<Capture> {
        let sealed =
            std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        let plain =
            self.cipher.open(&sealed).map_err(|err| match err.for_capture(&self.shown(path)) {
                err @ CipherError::WrongKey(_) => anyhow!("{err}"),
                err => anyhow!("cannot open {}: {err}", path.display()),
            })?;
        let mut capture = Capture::from_json(&plain)
            .with_context(|| format!("invalid capture in {}", path.display()))?;
        // An earlier version did not read compressed bodies, so it left their secrets in clear.
        self.redactor().mask_unsearched(&mut capture);
        Ok(capture)
    }

    /// Seals `capture` with this project's key into `path`, making its folder.
    ///
    /// # Errors
    /// The capture is not valid or the file cannot be written.
    pub fn write_sealed(&self, path: &Path, capture: &Capture) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let sealed = self.cipher.seal(&capture.to_json()?);
        std::fs::write(path, sealed).with_context(|| format!("cannot write {}", path.display()))
    }

    /// `path` relative to the project root, with `/` between its parts on every OS. Kept checks
    /// are committed, so their shown path is the same on every machine.
    #[must_use]
    pub fn shown(&self, path: &Path) -> String {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return path.display().to_string();
        };
        let parts: Vec<_> =
            relative.components().map(|c| c.as_os_str().to_string_lossy()).collect();
        parts.join("/")
    }

    /// The folder of kept checks. A kept trace is the subfolder `trace-<trace_id>`.
    #[must_use]
    pub fn checks_dir(&self) -> PathBuf {
        self.dir().join(CHECKS)
    }

    /// The opaque ID that names this project's record stats in the sink. It is random and kept
    /// in the project (in `[store] cache_dir` when that is set and the project has none yet), so
    /// a restart replaces the old stats object, and no host name leaves the machine.
    ///
    /// # Errors
    /// The file cannot be read or written, or it holds something other than an ID.
    pub fn record_source(&self) -> Result<String> {
        let mut path = self.dir().join(RECORD_SOURCE);
        if self.config.store.cache_dir.is_some() && !path.exists() {
            path = cache_dir(&self.root, &self.config).join(RECORD_SOURCE);
        }
        match std::fs::read_to_string(&path) {
            Ok(id) => {
                let id = id.trim();
                let valid = id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit());
                ensure!(valid, "{} does not hold a record ID", path.display());
                Ok(id.to_owned())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut bytes = [0u8; 8];
                reproit_engine::os_random(&mut bytes);
                let id = format!("{:016x}", u64::from_le_bytes(bytes));
                write_new(&path, id.as_bytes())?;
                Ok(id)
            }
            Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Seals `capture` into the checks folder and returns the path.
    ///
    /// # Errors
    /// The capture is not valid or the file cannot be written.
    pub fn write_check(&self, capture: &Capture) -> Result<PathBuf> {
        let path = self.check_path(&capture.id);
        self.write_sealed(&path, capture)?;
        Ok(path)
    }

    /// # Errors
    /// The capture is not in the store or does not load.
    pub async fn load_capture(&self, id: &CaptureId) -> Result<Capture> {
        let loaded = self.store.load(id).await.map_err(|err| match err {
            // The sink error names its object file, which the user never typed.
            reproit_engine::EngineError::NotFound(_) => {
                anyhow!("no capture {id} in the sink (see `reproit list`)")
            }
            err => anyhow!("cannot load capture {id}: {err}"),
        });
        loaded.map(|mut capture| {
            self.redactor().mask_unsearched(&mut capture);
            capture
        })
    }
}

fn set_timeouts(config: &Config) {
    reproit_proxy::set_idle_timeout_ms(config.proxy.idle_timeout_secs * 1000);
    reproit_proxy::set_upstream_timeout_ms(config.record.upstream_timeout_secs * 1000);
}

/// The entries of `dir`, or none when it does not exist.
///
/// # Errors
/// The folder cannot be read.
pub fn dir_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => Ok(entries.collect::<std::io::Result<_>>()?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", dir.display())),
    }
}

/// # Errors
/// `text` is not a capture ID.
pub fn parse_id(text: &str) -> Result<CaptureId> {
    CaptureId::try_from(text.to_owned())
        .map_err(|_| anyhow!("{text:?} is not a capture id (f-<13 digits>-<8 hex>)"))
}

fn redactor(config: &Config) -> Redactor {
    let redactor = Redactor::new(&config.redact.headers, &config.redact.fields);
    if config.redact.inbound { redactor } else { redactor.keep_inbound() }
}

fn cloud(config: &Config) -> Result<Cloud> {
    let name = &config.sink.api_key_env;
    let key = std::env::var(name).ok().filter(|k| !k.is_empty());
    let url = config.sink.cloud_url.trim_end_matches('/');
    let key = key.with_context(|| {
        format!(
            "{name} is not set. Create a key at {url}/app/settings (ci for CI, ingest for \
             production), then export it."
        )
    })?;
    Ok(Cloud::new(url, key).with_key_env(name))
}

/// Where Cloud blobs are cached by default. Git ignores it.
const CACHE: &str = "cache";

pub(crate) fn cache_dir(root: &Path, config: &Config) -> PathBuf {
    match &config.store.cache_dir {
        Some(dir) => root.join(dir),
        None => root.join(DIR).join(CACHE),
    }
}

/// Writes a file of this process, making its folder.
pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    path.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, bytes))
        .with_context(|| format!("cannot write {} ({WRITABLE_HINT})", path.display()))
}

fn sink(root: &Path, config: &Config, redactor: &Redactor) -> Result<Sink> {
    let sink = &config.sink;
    match sink.kind {
        SinkKind::Local => return Ok(Sink::Local { dir: root.join(&sink.path) }),
        SinkKind::Cloud => {
            let cache = cache_dir(root, config);
            return Ok(Sink::Cloud(CloudSink::new(cloud(config)?, cache, redactor.clone())));
        }
        SinkKind::S3 => {}
    }
    let env = |name: &str| std::env::var(name).with_context(|| format!("S3 sink needs ${name}"));
    let region = sink.region.clone().unwrap_or_else(|| "us-east-1".into());
    let endpoint =
        sink.endpoint.clone().unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
    Ok(Sink::S3(S3Sink::new(S3Config {
        endpoint,
        bucket: sink.bucket.clone().unwrap_or_default(),
        region,
        prefix: sink.prefix.clone().unwrap_or_default(),
        access_key_id: env("AWS_ACCESS_KEY_ID")?,
        secret_access_key: env("AWS_SECRET_ACCESS_KEY")?,
        session_token: std::env::var("AWS_SESSION_TOKEN").ok(),
    })))
}
