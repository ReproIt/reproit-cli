//! `reproit proxy`: record mode. Every call goes upstream, and each failed inbound request
//! becomes a capture in the sink.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::sys::signal::Signal;
use reproit_engine::Recorder;
use reproit_proxy::{HttpMode, Mode, UpstreamTls};
use reproit_record::Limits;
use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};

use crate::app::{self, App, Output};
use crate::appenv::{self, EnvMode};
use crate::project::Project;
use crate::servers::{self, Spec};
use crate::urls::DepUrl;

/// How long a stopped app may leave ops in flight before their crash captures are given up.
const SETTLE: Duration = Duration::from_secs(2);

/// Runs record mode. With `argv` it runs the app and returns its exit code. Without it, it
/// prints the environment for the app and runs until SIGINT or SIGTERM.
///
/// # Errors
/// A listener cannot bind, an upstream URL is bad, or the app cannot start.
pub async fn run(project: &Project, argv: &[String]) -> Result<i32> {
    let config = &project.config;
    let inherited = |name: &str| std::env::var(name).ok();
    let mysql_upstream = appenv::upstream(&config.env.mysql, &inherited)?;
    let mongodb_upstream = appenv::upstream(&config.env.mongodb, &inherited)?;
    let ca = project.ca()?;
    let bundle = project.ca_bundle();
    let bundle = (ca.is_some() && bundle.is_file()).then_some(bundle);
    let recorder = Recorder::new(project.store.clone(), project.redactor(), Limits::DEFAULT);
    let ca_pem = match &config.proxy.upstream_ca {
        Some(path) => Some(std::fs::read(project.root.join(path)).context("[proxy] upstream_ca")?),
        None => None,
    };
    let pg = tls_mode(&config.env.database, &inherited, ca_pem.as_deref())?;
    let redis = tls_mode(&config.env.redis, &inherited, ca_pem.as_deref())?;
    let record = |upstream| Mode::Record { upstream, tls: None };
    let spec = Spec {
        control: &config.proxy.control,
        http: &config.proxy.http,
        http_mode: HttpMode::Record,
        ca,
        postgres: pg.map(|mode| (config.proxy.postgres.as_str(), mode)),
        redis: redis.map(|mode| (config.proxy.redis.as_str(), mode)),
        mysql: mysql_upstream.map(|u| (config.proxy.mysql.as_str(), record(u))),
        mongodb: mongodb_upstream.map(|u| (config.proxy.mongodb.as_str(), record(u))),
    };
    let running = servers::start(spec, recorder.clone(), recorder.clone()).await?;
    let mode = EnvMode::Record { no_proxy: &config.proxy.no_proxy };
    let env = appenv::app_env(&mode, &running.addrs, &config.env, &inherited, bundle.as_deref())?;
    // Handlers go in before the spawn: a child inherits an ignored SIGINT (as in a background
    // shell job), and Python, for one, then never stops on the forwarded signal.
    let mut signals = Signals::new()?;
    let code = if argv.is_empty() {
        print_env(&env)?;
        signals.next().await;
        0
    } else {
        let mut app = App::spawn(argv, &std::env::current_dir()?, &env, Output::Inherit)?;
        let code = supervise(&mut app, &mut signals).await?;
        // Requests open when the app ended become crash captures once the control server sees
        // the shim connection close. Wait for that before the flush.
        recorder.settle(SETTLE).await;
        code
    };
    recorder.flush().await;
    let stats = json!({"record": recorder.stats(), "proxies": running.stats_json()});
    eprintln!("{stats}");
    running.stop();
    Ok(code)
}

/// Record mode for the proxy behind the URL in `name`, with TLS upstream when the URL asks for it.
/// One `UpstreamTls` per upstream host, so the server name matches the URL.
fn tls_mode(
    name: &str,
    inherited: &dyn Fn(&str) -> Option<String>,
    ca_pem: Option<&[u8]>,
) -> Result<Option<Mode>> {
    let Some(url) = inherited(name) else { return Ok(None) };
    let url = DepUrl::parse(&url).with_context(|| format!("${name}"))?;
    let tls = if url.wants_tls() {
        let tls =
            UpstreamTls::new(url.host(), ca_pem).with_context(|| format!("TLS for ${name}"))?;
        Some(Arc::new(tls))
    } else {
        None
    };
    Ok(Some(Mode::Record { upstream: url.upstream(), tls }))
}

fn print_env(env: &[(String, String)]) -> Result<()> {
    let mut out = std::io::stdout().lock();
    for (name, value) in env {
        writeln!(out, "{name}={value}")?;
    }
    out.flush()?;
    Ok(())
}

struct Signals {
    int: tokio::signal::unix::Signal,
    term: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> Result<Self> {
        Ok(Self {
            int: signal(SignalKind::interrupt()).context("cannot watch SIGINT")?,
            term: signal(SignalKind::terminate()).context("cannot watch SIGTERM")?,
        })
    }

    async fn next(&mut self) -> Signal {
        tokio::select! {
            _ = self.int.recv() => Signal::SIGINT,
            _ = self.term.recv() => Signal::SIGTERM,
        }
    }
}

/// Waits for the app and forwards SIGINT and SIGTERM to it. The app runs in its own process
/// group, so a terminal Ctrl-C reaches it only through this forward.
async fn supervise(app: &mut App, signals: &mut Signals) -> Result<i32> {
    loop {
        tokio::select! {
            status = app.wait() => return Ok(app::exit_code(status?)),
            sig = signals.next() => app.signal(sig),
        }
    }
}
