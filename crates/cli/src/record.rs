//! `reproit proxy`: record mode. Every call goes upstream, and each failed inbound request
//! becomes a capture in the sink.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use reproit_engine::{DEFAULT_COOLDOWN, Notifier, RecordStats, Recorder, Store, printable};
use reproit_proxy::HttpMode;
use reproit_record::{Limits, Protocol};
use serde_json::json;
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;

use crate::app::{self, App, Output, Stop};
use crate::appenv::{self, Addrs, AppEnv, EnvMode};
use crate::config::Config;
use crate::hash_seed;
use crate::output;
use crate::pairs;
use crate::project::Project;
use crate::queues;
use crate::servers::{self, Spec};
use crate::tail;
use crate::timezone;
use crate::upstream;

/// How long a stopped app may leave ops in flight before their crash captures are given up.
const SETTLE: Duration = Duration::from_secs(2);

/// How long the exit waits for captures on their way to the sink, and for the stats write. A
/// stalled sink must not hold a stopping proxy past the grace period of its supervisor.
const FLUSH_LIMIT: Duration = Duration::from_secs(20);

/// How often the proxy reads its ambiguity counts. It saves them only when they change.
const POLL: Duration = Duration::from_secs(5);

/// Runs record mode. With `argv` it runs the app and returns its exit code. Without it, it
/// prints the environment for the app and runs until SIGINT or SIGTERM.
///
/// # Errors
/// A listener cannot bind, or the app cannot start.
pub async fn run(project: &Project, argv: &[String]) -> Result<i32> {
    let config = &project.config;
    let shell = |name: &str| std::env::var(name).ok();
    let (ca, bundle) = project.interception()?.map_or((None, None), |(ca, b)| (Some(ca), b));
    let recorder = recorder(project)?;
    let (ca_pem, upstream_tls) = upstream::upstream_ca(project)?;
    let (ca_pem, names) = (ca_pem.as_deref(), &config.env);
    // Everything below sees the pinned URL, so a MongoDB cluster works as one plain server.
    let mongo = upstream::pinned_mongo(&names.mongodb, &shell, ca_pem).await;
    let pinned =
        |name: &str| mongo.clone().filter(|_| name == names.mongodb).or_else(|| shell(name));
    let paired = pairs::record(names, &pinned);
    paired.warnings.iter().for_each(|warning| eprintln!("{warning}"));
    // A URL variable of another server than the recorded one stays as it is.
    let inherited =
        |name: &str| pinned(name).filter(|_| !paired.hidden.iter().any(|hidden| hidden == name));
    let mode = |protocol, name: &str| {
        paired.mode(protocol, name, &inherited, ca_pem, config.proxy.postgres_tls)
    };
    let targets = config.notify.targets(shell)?;
    let cooldown = config.notify.cooldown_secs.map_or(DEFAULT_COOLDOWN, Duration::from_secs);
    let notifier = Notifier::attach(&recorder, targets, cooldown)?;
    // Saving zero counts at start clears the warning of an earlier run of this project.
    let source = project.record_source()?;
    save(&project.store, &source, &recorder.stats()).await;
    let watcher = tokio::spawn(watch(recorder.clone(), project.store.clone(), source.clone()));
    let tail = tail::spawn(project, recorder.clone());
    let retry = (project.store.has_local_cache())
        .then(|| tokio::spawn(retry_uploads(project.store.clone())));
    let shown = paired.names(names);
    let spec = Spec {
        env: &shown,
        control: &config.proxy.control,
        http: &config.proxy.http,
        http_mode: HttpMode::Record,
        ca,
        routes: Arc::new([]),
        upstream_tls,
        postgres: mode(Protocol::Postgres, &names.database)
            .map(|mode| (config.proxy.postgres.as_str(), mode)),
        redis: mode(Protocol::Redis, &names.redis).map(|mode| (config.proxy.redis.as_str(), mode)),
        mysql: mode(Protocol::Mysql, &names.mysql).map(|mode| (config.proxy.mysql.as_str(), mode)),
        mssql: mode(Protocol::Mssql, &names.mssql).map(|mode| (config.proxy.mssql.as_str(), mode)),
        mongodb: mode(Protocol::Mongo, &names.mongodb)
            .map(|mode| (config.proxy.mongodb.as_str(), mode)),
        nats: mode(Protocol::Nats, &names.nats).map(|mode| (config.proxy.nats.as_str(), mode)),
        amqp: mode(Protocol::Amqp, &names.amqp).map(|mode| (config.proxy.amqp.as_str(), mode)),
        kafka: mode(Protocol::Kafka, &names.kafka).map(|mode| (config.proxy.kafka.as_str(), mode)),
        queues: None,
    };
    let running = servers::start(spec, recorder.clone(), recorder.clone()).await?;
    let shells: [upstream::Env; 2] = [&inherited, &pinned];
    let env = record_env(project, &recorder, &running.addrs, &paired, shells, bundle.as_deref())?;
    // Handlers go in before the spawn: a child inherits an ignored SIGINT (as in a background
    // shell job), and Python, for one, then never stops on the forwarded signal.
    let mut signals = Signals::new()?;
    // With no argv the `[app] command` runs from the project root, as in replay.
    let (argv, dir) = match argv {
        [] => (config.app.command.as_slice(), project.root.clone()),
        argv => (argv, std::env::current_dir()?),
    };
    let code = if argv.is_empty() {
        print_env(&env.set)?;
        signals.next().await;
        0
    } else {
        let mut app = App::spawn(argv, &dir, &env, &Output::Inherit)?;
        let code = supervise(&mut app, &mut signals, &recorder).await?;
        // Requests open when the app ended become crash captures once the control server sees
        // the shim connection close. Wait for that before the flush.
        recorder.settle(SETTLE).await;
        code
    };
    tokio::select! {
        () = recorder.flush() => {}
        _ = signals.next() => {}
        () = tokio::time::sleep(FLUSH_LIMIT) => {}
    }
    let unwritten = recorder.pending_writes();
    if unwritten > 0 {
        eprintln!("reproit: stopped before {unwritten} captures were written to the sink");
    }
    watcher.abort();
    retry.iter().for_each(JoinHandle::abort);
    tail.iter().for_each(JoinHandle::abort);
    let record = RecordStats { evicted: project.store.evicted(), ..recorder.stats() };
    let saved = tokio::time::timeout(FLUSH_LIMIT, save(&project.store, &source, &record)).await;
    if saved.is_err() {
        eprintln!("reproit: cannot save record stats to the sink: timed out");
    }
    if let Some(notifier) = &notifier {
        notifier.drain().await;
    }
    let notify = notifier.as_ref().map(|n| n.errors());
    let suppressed = notifier.map(|n| n.suppressed());
    let stats = json!({"record": &record, "notify_errors": notify, "notify_suppressed": suppressed,
            "proxies": running.stats_json()});
    eprintln!("{stats}");
    for warning in output::warning(&record)
        .into_iter()
        .chain(output::suppressed(&record, project.config.record.cooldown_secs))
    {
        eprintln!("{warning}");
    }
    drop(running);
    Ok(code)
}

/// The variables of the recorded app, and in `recorder` the backend variables that its captures
/// keep. `pinned` is the environment with the URL variables of other servers still in it.
fn record_env(
    project: &Project,
    recorder: &Recorder,
    addrs: &Addrs,
    paired: &pairs::Recording,
    [inherited, pinned]: [upstream::Env; 2],
    bundle: Option<&Path>,
) -> Result<AppEnv> {
    let config = &project.config;
    let mode = EnvMode::Record { no_proxy: &config.proxy.no_proxy };
    let mut env = appenv::app_env(&mode, addrs, &config.env, inherited, bundle)?;
    paired.apply(&mut env, addrs, pinned, bundle.is_some());
    env.set.push(appenv::redis_proxy_env([addrs.redis, None]));
    env.set.push(appenv::postgres_proxy_env(addrs.postgres));
    let seed = std::env::var(hash_seed::NAME).ok();
    env.set.extend(run_env(config, recorder, seed.as_deref()));
    let vars = queues::files(&project.root).into_iter().chain(queues::shell());
    let mut backends = appenv::backend_env(addrs, &config.env, inherited)?;
    backends.extend(paired.shapes.clone());
    recorder.set_backend_env(queues::with_shapes(backends, vars, &config.env));
    Ok(env)
}

/// The recorder with the `[record]` and `[trace]` settings of the project.
fn recorder(project: &Project) -> Result<Arc<Recorder>> {
    let config = &project.config;
    let recorder = Recorder::new(project.store.clone(), project.redactor(), Limits::DEFAULT);
    recorder.set_cooldown(Duration::from_secs(config.record.cooldown_secs));
    recorder.set_ignore_paths(config.record.ignore_paths.clone());
    recorder.set_sample_success(Duration::from_secs(config.record.sample_success_cooldown_secs));
    let trace = &config.trace;
    let tail_bytes = usize::try_from(trace.tail_buffer_mb << 20)?;
    recorder.set_tail_capture(Duration::from_secs(trace.tail_capture_secs), tail_bytes);
    if let Some(service) = config.service_name(&project.root) {
        recorder.set_service(service);
    }
    if let Some(timezone) = timezone::host() {
        recorder.set_timezone(timezone);
    }
    Ok(recorder)
}

/// The trace variables, and a hash seed that the captures of this run keep.
fn run_env(config: &Config, recorder: &Recorder, seed: Option<&str>) -> Vec<(String, String)> {
    let mut env = appenv::trace_env(&config.trace, None);
    if let Some(seed) = hash_seed::for_record(seed) {
        recorder.set_python_hash_seed(seed);
        env.push(hash_seed::env(seed));
    }
    env
}

fn print_env(env: &[(String, String)]) -> Result<()> {
    let mut out = std::io::stdout().lock();
    for (name, value) in env {
        writeln!(out, "{name}={value}")?;
    }
    out.flush()?;
    eprintln!(
        "reproit: proxies are ready. Start the app with these variables, or run: reproit proxy -- \
         <command>"
    );
    Ok(())
}

#[cfg(unix)]
struct Signals {
    int: tokio::signal::unix::Signal,
    term: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn new() -> Result<Self> {
        Ok(Self {
            int: signal(SignalKind::interrupt()).context("cannot watch SIGINT")?,
            term: signal(SignalKind::terminate()).context("cannot watch SIGTERM")?,
        })
    }

    async fn next(&mut self) -> Stop {
        tokio::select! {
            _ = self.int.recv() => Stop::Interrupt,
            _ = self.term.recv() => Stop::Terminate,
        }
    }
}

/// Windows has only Ctrl+C here. The stream is registered at once, so that a Ctrl+C during the
/// spawn is not lost.
#[cfg(windows)]
struct Signals {
    ctrl_c: tokio::signal::windows::CtrlC,
}

#[cfg(windows)]
impl Signals {
    fn new() -> Result<Self> {
        Ok(Self { ctrl_c: tokio::signal::windows::ctrl_c().context("cannot watch Ctrl+C")? })
    }

    async fn next(&mut self) -> Stop {
        let _ = self.ctrl_c.recv().await;
        Stop::Interrupt
    }
}

/// Waits for the app and forwards the stop requests to it. On Unix the app runs in its own process
/// group, so a terminal Ctrl-C reaches it only through this forward.
async fn supervise(app: &mut App, signals: &mut Signals, recorder: &Recorder) -> Result<i32> {
    loop {
        tokio::select! {
            status = app.wait() => return Ok(app::exit_code(status?)),
            sig = signals.next() => {
                recorder.stopping();
                app.signal(sig);
            }
        }
    }
}

/// Saves the stats. A sink error costs only the warning in `reproit list`, so it fails open.
async fn save(store: &Store, source: &str, stats: &RecordStats) {
    if let Err(err) = store.save_stats(source, stats).await {
        let err = err.to_string();
        eprintln!("reproit: cannot save record stats to the sink: {}", printable(&err));
    }
}

/// Sends the captures that an earlier run could not. It runs beside the app and fails open.
async fn retry_uploads(store: Arc<Store>) {
    match store.retry_uploads().await {
        Ok(0) => {}
        Ok(n) => eprintln!("reproit: uploaded {n} captures that an earlier run could not"),
        Err(err) => {
            let err = err.to_string();
            let err = printable(&err);
            eprintln!("reproit: cannot upload the captures of an earlier run: {err}");
        }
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
