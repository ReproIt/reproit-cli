//! The environment that `reproit` gives the app. See the table in docs/protocol.md.

use std::net::SocketAddr;
use std::path::Path;

use anyhow::Result;

use reproit_record::Capture;

use crate::config::{EnvNames, Trace};
use crate::urls::DepUrl;

/// Where the engine and proxies listen. A proxy that is not running has no address.
#[derive(Clone, Copy, Debug)]
pub struct Addrs {
    pub control: SocketAddr,
    pub http: SocketAddr,
    pub postgres: Option<SocketAddr>,
    pub redis: Option<SocketAddr>,
    pub mysql: Option<SocketAddr>,
    pub mongodb: Option<SocketAddr>,
}

#[derive(Debug)]
pub enum EnvMode<'a> {
    Record { no_proxy: &'a str },
    Replay { port_env: &'a str, port: u16 },
}

/// The variables to set on the app. `inherited` reads the environment of `reproit`.
///
/// # Errors
/// An inherited database or cache URL cannot be parsed.
pub fn app_env(
    mode: &EnvMode,
    addrs: &Addrs,
    names: &EnvNames,
    inherited: &dyn Fn(&str) -> Option<String>,
    ca_bundle: Option<&Path>,
) -> Result<Vec<(String, String)>> {
    let proxy = format!("http://{}", addrs.http);
    let (mode_name, no_proxy) = match mode {
        EnvMode::Record { no_proxy } => ("record", *no_proxy),
        EnvMode::Replay { .. } => ("replay", ""),
    };
    let mut env: Vec<(String, String)> = vec![
        ("REPROIT_MODE".into(), mode_name.into()),
        ("REPROIT_CONTROL".into(), addrs.control.to_string()),
    ];
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        env.push((name.into(), proxy.clone()));
    }
    env.push(("NO_PROXY".into(), no_proxy.into()));
    env.push(("no_proxy".into(), no_proxy.into()));
    env.push(("NODE_USE_ENV_PROXY".into(), "1".into()));
    if let Some(bundle) = ca_bundle {
        for name in ["NODE_EXTRA_CA_CERTS", "SSL_CERT_FILE", "REQUESTS_CA_BUNDLE"] {
            env.push((name.into(), bundle.display().to_string()));
        }
    }
    if let EnvMode::Replay { port_env, port } = mode {
        env.push(((*port_env).into(), port.to_string()));
    }
    let deps = [
        (&names.database, addrs.postgres, "postgres://reproit:reproit@127.0.0.1"),
        (&names.redis, addrs.redis, "redis://127.0.0.1"),
        (&names.mysql, addrs.mysql, "mysql://reproit:reproit@127.0.0.1"),
        (&names.mongodb, addrs.mongodb, "mongodb://127.0.0.1"),
    ];
    for (name, addr, fallback) in deps {
        let Some(addr) = addr else { continue };
        let replay = matches!(mode, EnvMode::Replay { .. });
        let url = match inherited(name) {
            Some(url) if replay => DepUrl::parse(&url)?.without_mongo_login(),
            Some(url) => DepUrl::parse(&url)?,
            None if replay => DepUrl::parse(&format!("{fallback}:1{}", db_suffix(fallback)))?,
            None => continue,
        };
        env.push((name.clone(), url.app_url(addr)));
    }
    Ok(env)
}

/// The trace and job variables of docs/protocol.md, "Traces, jobs, and forced captures".
/// `job` is the capture of a job replay.
#[must_use]
pub fn trace_env(trace: &Trace, job: Option<&Capture>) -> Vec<(String, String)> {
    let mut env = vec![("REPROIT_INTERNAL_HOSTS".to_owned(), trace.internal_hosts.join(","))];
    if let Some(name) = job.and_then(Capture::job_name) {
        env.push(("REPROIT_REPLAY_JOB".to_owned(), name.to_owned()));
        env.push((
            "REPROIT_REPLAY_OP".to_owned(),
            job.map(|c| c.op_id.to_string()).unwrap_or_default(),
        ));
    }
    env
}

fn db_suffix(fallback: &str) -> &'static str {
    match fallback.split_once(':').map(|(scheme, _)| scheme) {
        Some("postgres" | "mysql" | "mongodb") => "/reproit",
        _ => "",
    }
}

/// The upstream `host:port` for the proxy behind `name`, when the variable is set.
///
/// # Errors
/// The variable is set but is not a URL with a host.
pub fn upstream(name: &str, inherited: &dyn Fn(&str) -> Option<String>) -> Result<Option<String>> {
    inherited(name)
        .map(|url| {
            DepUrl::parse(&url).map(|u| u.upstream()).map_err(|err| err.context(format!("${name}")))
        })
        .transpose()
}
