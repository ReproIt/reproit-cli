//! `reproit proxy`: record mode. Every call goes upstream, and each failed inbound request
//! becomes a capture in the sink.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use reproit_engine::{DEFAULT_COOLDOWN, Notifier, RecordStats, Recorder, Store};
use reproit_proxy::{HttpMode, HttpUpstreamTls, Mode, UpstreamTls};
use reproit_record::{Limits, Protocol};
use serde_json::json;
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;

use crate::app::{self, App, Output, Stop};
use crate::appenv::{self, EnvMode};
use crate::output;
use crate::project::Project;
use crate::servers::{self, Spec};
use crate::tail;
use crate::urls::parse_dep;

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
/// A listener cannot bind, an upstream URL is bad, or the app cannot start.
pub async fn run(project: &Project, argv: &[String]) -> Result<i32> {
    let config = &project.config;
    let inherited = |name: &str| std::env::var(name).ok();
    let (ca, bundle) = project.interception()?.map_or((None, None), |(ca, b)| (Some(ca), b));
    let recorder = recorder(project)?;
    let (ca_pem, upstream_tls) = upstream_ca(project)?;
    let pg = tls_mode(Protocol::Postgres, &config.env.database, &inherited, ca_pem.as_deref())?;
    let redis = tls_mode(Protocol::Redis, &config.env.redis, &inherited, ca_pem.as_deref())?;
    let mysql = tls_mode(Protocol::Mysql, &config.env.mysql, &inherited, ca_pem.as_deref())?;
    let tds = tls_mode(Protocol::Mssql, &config.env.mssql, &inherited, ca_pem.as_deref())?;
    let mongodb = tls_mode(Protocol::Mongo, &config.env.mongodb, &inherited, ca_pem.as_deref())?;
    let nats = tls_mode(Protocol::Nats, &config.env.nats, &inherited, ca_pem.as_deref())?;
    let amqp = tls_mode(Protocol::Amqp, &config.env.amqp, &inherited, ca_pem.as_deref())?;
    let kafka = tls_mode(Protocol::Kafka, &config.env.kafka, &inherited, ca_pem.as_deref())?;
    let targets = config.notify.targets(inherited)?;
    let cooldown = config.notify.cooldown_secs.map_or(DEFAULT_COOLDOWN, Duration::from_secs);
    let notifier = Notifier::attach(&recorder, targets, cooldown)?;
    // Saving zero counts at start clears the warning of an earlier run of this project.
    let source = project.record_source()?;
    save(&project.store, &source, &recorder.stats()).await;
    let watcher = tokio::spawn(watch(recorder.clone(), project.store.clone(), source.clone()));
    let tail = tail::spawn(project, recorder.clone());
    let spec = Spec {
        control: &config.proxy.control,
        http: &config.proxy.http,
        http_mode: HttpMode::Record,
        ca,
        routes: Arc::new([]),
        upstream_tls,
        postgres: pg.map(|mode| (config.proxy.postgres.as_str(), mode)),
        redis: redis.map(|mode| (config.proxy.redis.as_str(), mode)),
        mysql: mysql.map(|mode| (config.proxy.mysql.as_str(), mode)),
        mssql: tds.map(|mode| (config.proxy.mssql.as_str(), mode)),
        mongodb: mongodb.map(|mode| (config.proxy.mongodb.as_str(), mode)),
        nats: nats.map(|mode| (config.proxy.nats.as_str(), mode)),
        amqp: amqp.map(|mode| (config.proxy.amqp.as_str(), mode)),
        kafka: kafka.map(|mode| (config.proxy.kafka.as_str(), mode)),
    };
    let running = servers::start(spec, recorder.clone(), recorder.clone()).await?;
    let mode = EnvMode::Record { no_proxy: &config.proxy.no_proxy };
    let mut env =
        appenv::app_env(&mode, &running.addrs, &config.env, &inherited, bundle.as_deref())?;
    env.set.extend(appenv::trace_env(&config.trace, None));
    recorder.set_backend_env(appenv::backend_env(&running.addrs, &config.env, &inherited)?);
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
        let mut app = App::spawn(argv, &dir, &env, Output::Inherit)?;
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

/// Record mode for the proxy behind the URL in `name`, with TLS upstream when the URL asks for it.
/// One `UpstreamTls` per upstream host, so the server name matches the URL.
/// The `[proxy] upstream_ca` PEM and the HTTP proxy trust built from it.
type UpstreamCa = (Option<Vec<u8>>, Option<Arc<HttpUpstreamTls>>);

fn upstream_ca(project: &Project) -> Result<UpstreamCa> {
    let ca_pem = (project.config.proxy.upstream_ca.as_ref())
        .map(|path| std::fs::read(project.root.join(path)).context("[proxy] upstream_ca"))
        .transpose()?;
    let tls = ca_pem
        .as_deref()
        .map(|pem| HttpUpstreamTls::new(pem).context("[proxy] upstream_ca"))
        .transpose()?
        .map(Arc::new);
    Ok((ca_pem, tls))
}

fn tls_mode(
    protocol: Protocol,
    name: &str,
    inherited: &dyn Fn(&str) -> Option<String>,
    ca_pem: Option<&[u8]>,
) -> Result<Option<Mode>> {
    let Some(url) = inherited(name) else { return Ok(None) };
    let url = parse_dep(protocol, &url).with_context(|| format!("${name}"))?;
    // `TrustServerCertificate=True` means the app skips the check, so the proxy skips it too.
    let trust_any = protocol == Protocol::Mssql && url.trusts_server_certificate();
    let tls = url
        .wants_tls()
        .then(|| {
            let tls = if trust_any {
                UpstreamTls::trust_any(url.host())
            } else {
                UpstreamTls::new(url.host(), ca_pem)
            };
            tls.with_context(|| format!("TLS for ${name}"))
        })
        .transpose()?
        .map(Arc::new);
    Ok(Some(Mode::Record { upstream: url.upstream(), tls }))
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
    Ok(recorder)
}

fn print_env(env: &[(String, String)]) -> Result<()> {
    let mut out = std::io::stdout().lock();
    for (name, value) in env {
        writeln!(out, "{name}={value}")?;
    }
    Ok(out.flush()?)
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
