//! `reproit proxy`: record mode. Every call goes upstream, and each failed inbound request
//! becomes a capture in the sink.

use std::io::Write;

use anyhow::{Context, Result};
use nix::sys::signal::Signal;
use reproit_engine::Recorder;
use reproit_proxy::{HttpMode, Mode};
use reproit_record::Limits;
use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};

use crate::app::{self, App, Output};
use crate::appenv::{self, EnvMode};
use crate::project::Project;
use crate::servers::{self, Spec};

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
    let ca = project.ca()?;
    let bundle = project.ca_bundle();
    let bundle = (ca.is_some() && bundle.is_file()).then_some(bundle);
    let recorder = Recorder::new(project.store.clone(), project.redactor(), Limits::DEFAULT);
    let record = |upstream| Mode::Record { upstream };
    let spec = Spec {
        control: &config.proxy.control,
        http: &config.proxy.http,
        http_mode: HttpMode::Record,
        ca,
        postgres: pg_upstream.map(|u| (config.proxy.postgres.as_str(), record(u))),
        redis: redis_upstream.map(|u| (config.proxy.redis.as_str(), record(u))),
    };
    let running = servers::start(spec, recorder.clone(), recorder.clone()).await?;
    let mode = EnvMode::Record { no_proxy: &config.proxy.no_proxy };
    let env = appenv::app_env(&mode, &running.addrs, &config.env, &inherited, bundle.as_deref())?;
    let code = if argv.is_empty() {
        print_env(&env)?;
        wait_for_signal().await?;
        0
    } else {
        let mut app = App::spawn(argv, &std::env::current_dir()?, &env, Output::Inherit)?;
        supervise(&mut app).await?
    };
    recorder.flush().await;
    let stats = json!({"record": recorder.stats(), "proxies": running.stats_json()});
    eprintln!("{stats}");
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

async fn wait_for_signal() -> Result<()> {
    let mut int = signal(SignalKind::interrupt()).context("cannot watch SIGINT")?;
    let mut term = signal(SignalKind::terminate()).context("cannot watch SIGTERM")?;
    tokio::select! {
        _ = int.recv() => {}
        _ = term.recv() => {}
    }
    Ok(())
}

/// Waits for the app and forwards SIGINT and SIGTERM to it. The app runs in its own process
/// group, so a terminal Ctrl-C reaches it only through this forward.
async fn supervise(app: &mut App) -> Result<i32> {
    let mut int = signal(SignalKind::interrupt()).context("cannot watch SIGINT")?;
    let mut term = signal(SignalKind::terminate()).context("cannot watch SIGTERM")?;
    loop {
        tokio::select! {
            status = app.wait() => return Ok(app::exit_code(status?)),
            _ = int.recv() => app.signal(Signal::SIGINT),
            _ = term.recv() => app.signal(Signal::SIGTERM),
        }
    }
}
