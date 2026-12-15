//! `reproit proxy`: record mode. Every call goes upstream, and each failed inbound request
//! becomes a capture in the sink.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use nix::sys::signal::Signal;
use reproit_engine::{Notifier, RecordStats, Recorder, Store};
use reproit_proxy::{HttpMode, Mode};
use reproit_record::Limits;
use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};

use crate::app::{self, App, Output};
use crate::appenv::{self, EnvMode};
use crate::output;
use crate::project::Project;
use crate::servers::{self, Spec};

/// How often the proxy reads its ambiguity counts. It saves them only when they change.
const POLL: Duration = Duration::from_secs(5);

/// Runs record mode. With `argv` it runs the app and returns its exit code. Without it, it
/// prints the environment for the app and runs until SIGINT or SIGTERM.
///
/// # Errors
/// A listener cannot bind, an upstream URL is bad, or the app cannot start.
pub async fn run(project: &Project, argv: &[String]) -> Result<i32> {
    let config = &project.config;
    let inherited = |name: &str| std::env::var(name).ok();
    let pg_upstream = appenv::upstream(&config.env.database, &inherited)?;
    let redis_upstream = appenv::upstream(&config.env.redis, &inherited)?;
    let mysql_upstream = appenv::upstream(&config.env.mysql, &inherited)?;
    let mongodb_upstream = appenv::upstream(&config.env.mongodb, &inherited)?;
    let ca = project.ca()?;
    let bundle = project.ca_bundle();
    let bundle = (ca.is_some() && bundle.is_file()).then_some(bundle);
    let recorder = Recorder::new(project.store.clone(), project.redactor(), Limits::DEFAULT);
    let targets = config.notify.targets(inherited)?;
    let notifier = Notifier::attach(&recorder, targets)?;
    // Saving zero counts at start clears the warning of an earlier run on this host.
    let source = source();
    save(&project.store, &source, &recorder.stats()).await;
    let watcher = tokio::spawn(watch(recorder.clone(), project.store.clone(), source.clone()));
    let record = |upstream| Mode::Record { upstream, tls: None };
    let spec = Spec {
        control: &config.proxy.control,
        http: &config.proxy.http,
        http_mode: HttpMode::Record,
        ca,
        postgres: pg_upstream.map(|u| (config.proxy.postgres.as_str(), record(u))),
        redis: redis_upstream.map(|u| (config.proxy.redis.as_str(), record(u))),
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
        supervise(&mut app, &mut signals).await?
    };
    recorder.flush().await;
    watcher.abort();
    let record = recorder.stats();
    save(&project.store, &source, &record).await;
    let notify = notifier.map(|n| n.errors());
    let stats =
        json!({"record": &record, "notify_errors": notify, "proxies": running.stats_json()});
    eprintln!("{stats}");
    if let Some(warning) = output::warning(&record) {
        eprintln!("{warning}");
    }
    running.stop();
    Ok(code)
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

/// The stats object name of this process: the host name, so that a restart on the same host
/// replaces the old object and clears its warning.
fn source() -> String {
    let host = nix::unistd::gethostname().ok().and_then(|h| h.into_string().ok());
    host.filter(|h| !h.is_empty()).unwrap_or_else(|| "local".to_owned())
}

/// Saves the stats. A sink error costs only the warning in `reproit list`, so it fails open.
async fn save(store: &Store, source: &str, stats: &RecordStats) {
    if let Err(err) = store.save_stats(source, stats).await {
        eprintln!("reproit: cannot save record stats to the sink: {err}");
    }
}

/// Prints the warning when a protocol first makes a dropped request ambiguous, and saves the
/// stats when an ambiguity count changes. It runs until the task is aborted.
async fn watch(recorder: Arc<Recorder>, store: Arc<Store>, source: String) {
    let mut saved = RecordStats::default();
    loop {
        tokio::time::sleep(POLL).await;
        let stats = recorder.stats();
        let (old, now) = (&saved.ambiguous_by_protocol, &stats.ambiguous_by_protocol);
        let first = saved.dropped_ambiguous == 0 || now.keys().any(|p| !old.contains_key(p));
        if let Some(warning) = output::warning(&stats).filter(|_| first) {
            eprintln!("{warning}");
        }
        if (stats.dropped_ambiguous, now) != (saved.dropped_ambiguous, old) {
            save(&store, &source, &stats).await;
            saved = stats;
        }
    }
}
