//! `reproit trace <trace_id>`: replays one request across services. Each service with a capture
//! in the trace runs behind its own replay proxies. A call from one service to another goes live
//! to the local app of the callee, and every other call replays from the capture. See
//! docs/protocol.md, "Trace replay".

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use reproit_engine::{Hider, has_unreadable, message_strings};
use reproit_proxy::{Route, header};
use reproit_record::{Answer, Call, CallKey, Capture, Effect, Kind, TraceId, clean_name, label};
use serde_json::{Value, json};

use crate::app_ports::{AppPort, lease_ports};
use crate::config::SinkKind;
use crate::output;
use crate::portclash::{is_addr_in_use, port_taken};
use crate::project::Project;
use crate::replay::{Report, Run, Service, Verdict, save_proof, secrets};
use crate::system::ServiceSpec;

/// The most captures that `trace` reads from one sink to find the trace.
const MAX_SCAN: usize = 10_000;

/// One capture of the trace with the project of its service.
pub struct Member {
    pub name: String,
    pub project: Project,
    pub capture: Capture,
}

pub struct TraceRun {
    pub trace: TraceId,
    pub verdict: Verdict,
    pub json: Value,
    /// The text after `trace <trace_id>: `: the verdict, then one line per service.
    pub summary: String,
    pub upstream_sockets: u64,
    /// The transaction notes of all services. `summary` has them too.
    pub transaction_notes: String,
    /// For each member, the fingerprint of its proof when it has one.
    pub proofs: Vec<Option<String>>,
}

impl TraceRun {
    #[must_use]
    pub fn text(&self) -> String {
        format!("trace {}: {}", self.trace, self.summary)
    }
}

/// The folder of a kept trace inside the checks folder.
#[must_use]
pub fn kept_dir(project: &Project, trace: &TraceId) -> std::path::PathBuf {
    project.checks_dir().join(format!("trace-{trace}"))
}

/// Sets the display name of the kept trace in `dir`. Empty clears it. The file is plain text,
/// so naming needs none of the service keys.
///
/// # Errors
/// The file cannot be written.
pub fn set_kept_name(dir: &Path, name: Option<&str>) -> Result<()> {
    let path = dir.join("name");
    std::fs::write(&path, name.unwrap_or_default())
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The display name of the kept trace in `dir`. An empty or missing file means none.
///
/// # Errors
/// The file cannot be read or holds no valid name.
pub fn kept_name(dir: &Path) -> Result<Option<String>> {
    let path = dir.join("name");
    match std::fs::read_to_string(&path) {
        Ok(text) => clean_name(&text).map_err(|e| anyhow!("{}: {e}", path.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// The service names of the kept trace in `dir`, sorted. It reads file names only, so it needs
/// none of the service keys.
///
/// # Errors
/// The folder cannot be read.
pub fn kept_services(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let file = entry?.file_name().to_string_lossy().into_owned();
        names.extend(file.strip_suffix(".cap").map(str::to_owned));
    }
    names.sort();
    Ok(names)
}

/// Finds the captures of `trace` in the sink of each service, newest captures first.
///
/// # Errors
/// A service does not load, its sink cannot be listed, or no capture has the trace.
pub async fn find(services: &[ServiceSpec], trace: &TraceId) -> Result<Vec<Member>> {
    let (mut members, mut unopened) = (Vec::new(), Vec::new());
    for spec in services {
        let project = spec.open()?;
        // The Cloud list stops at 200 captures, so Cloud finds the trace by its ID.
        let ids = match project.config.sink.kind {
            SinkKind::Cloud => project.cloud()?.trace_ids(trace).await,
            _ => project.store.list().await,
        };
        let ids = ids.map_err(|e| anyhow!("{}: {e}", spec.name))?;
        // Services that share one key and one sink, or Cloud, list each other's captures. A
        // capture with no service name matches every service.
        let service = project.config.service_name(&project.root);
        let mut found = Vec::new();
        for id in ids.iter().rev().take(MAX_SCAN) {
            // A capture this key cannot open belongs to no trace that this command can replay.
            let loaded = project.load_capture(id).await;
            if let Err(err) = &loaded {
                unopened.push(format!("{err:#}"));
            }
            if let Ok(capture) = loaded
                && capture.trace_id.as_ref() == Some(trace)
                && (capture.service.is_none() || capture.service == service)
            {
                found.push(capture);
            }
        }
        if found.len() > 1 {
            let (name, n) = (&spec.name, found.len());
            bail!("service {name} has {n} captures in this trace: trace replay takes one");
        }
        let name = spec.name.clone();
        members.extend(found.pop().map(|capture| Member { name, project, capture }));
    }
    if members.is_empty() {
        let names: Vec<_> = services.iter().map(|s| s.name.as_str()).collect();
        let failed = unopened.first().map_or(String::new(), |first| {
            format!(". {} captures could not be opened: {first}", unopened.len())
        });
        bail!("no capture has trace {trace} in the sinks of {}{failed}", names.join(", "));
    }
    jobs_last(&mut members);
    Ok(members)
}

/// Loads a kept trace: one `<service>.cap` per service, sealed with that service's key.
///
/// # Errors
/// The folder cannot be read, or a file names an unknown service or does not open.
pub fn load_kept(dir: &Path, services: &[ServiceSpec]) -> Result<Vec<Member>> {
    let mut members = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()?.strip_suffix(".cap")) else {
            continue;
        };
        let spec = services
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| anyhow!("{} names no service of the system", path.display()))?;
        let project = spec.open()?;
        let capture = project.read_sealed(&path)?;
        members.push(Member { name: name.to_owned(), project, capture });
    }
    members.sort_by(|a, b| a.name.cmp(&b.name));
    jobs_last(&mut members);
    Ok(members)
}

/// A job runs when its app starts, not on a request, so the services it calls start first.
fn jobs_last(members: &mut [Member]) {
    members.sort_by_key(|member| member.capture.is_job());
}

/// Splits `host[:port]` and `[v6][:port]`. The host keeps no brackets.
fn split_authority(text: &str) -> (&str, Option<&str>) {
    if let Some(rest) = text.strip_prefix('[')
        && let Some((host, tail)) = rest.split_once(']')
    {
        return (host, tail.strip_prefix(':'));
    }
    text.rsplit_once(':').map_or((text, None), |(host, port)| (host, Some(port)))
}

/// The port of a host header without one is the default of the scheme that the parent used in
/// its outbound call to that host, because the header never says http or https.
fn default_port(host: &str, parent: &[Effect]) -> u16 {
    let secure = |url: &str| {
        let (scheme, rest) = url.split_once("://")?;
        let authority = rest.split(['/', '?', '#']).next()?;
        let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
        let (name, port) = split_authority(authority);
        Some(
            scheme.eq_ignore_ascii_case("https")
                && port.is_none()
                && name.eq_ignore_ascii_case(host),
        )
    };
    let https = parent
        .iter()
        .any(|e| matches!(&e.call, Call::Http { url, .. } if secure(url) == Some(true)));
    if https { 443 } else { 80 }
}

/// Where the caller sent a hop in production: the recorded `host` header.
fn route_of(member: &Member, caller: &Member, port: u16) -> Result<Route> {
    let capture = &member.capture;
    let value = header(&capture.request.headers, "host")
        .ok_or_else(|| anyhow!("the capture of {} has no host header", member.name))?;
    let (host, port_text) = split_authority(value);
    let host = host.to_ascii_lowercase();
    let bad = || anyhow!("the host header {value:?} of {} has no valid port", member.name);
    let recorded = match port_text {
        Some(text) => text.parse().map_err(|_| bad())?,
        None => default_port(&host, &caller.capture.effects),
    };
    Ok(Route {
        host,
        port: recorded,
        addr: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        op: capture.op_id.clone(),
        trace: capture.trace_id.clone(),
    })
}

/// Replays the members together and gives one line per service.
///
/// # Errors
/// A service does not start or its root request fails without an outcome.
pub async fn replay(
    trace: &TraceId,
    members: &[Member],
    answers: &BTreeMap<CallKey, Answer>,
) -> Result<TraceRun> {
    // Another process can take a free port before its service binds it, as in a single replay.
    // Every service stops before the next attempt, so new ports are free of this run.
    const PORT_ATTEMPTS: usize = 3;
    let captures = linked(members);
    // A secret of one service can reach the output of another one.
    let known: BTreeSet<_> =
        members.iter().zip(&captures).flat_map(|(m, c)| secrets(&m.project, c)).collect();
    let blind = captures.iter().any(has_unreadable);
    let printed = captures.iter().flat_map(message_strings).collect();
    let hider = |member: &Member| {
        let hider = Hider::new(&member.project.redactor(), &known);
        Arc::new(hider.printing_none_of(&printed).blind(blind))
    };
    let runs: Vec<_> =
        captures.into_iter().zip(members).map(|(c, m)| (c, answers.clone(), hider(m))).collect();
    for _ in 1..PORT_ATTEMPTS {
        let run = replay_once(trace, members, &runs).await;
        if !run.as_ref().is_err_and(is_addr_in_use) {
            return run;
        }
    }
    replay_once(trace, members, &runs).await
}

/// The captures with one placeholder for each secret, linked from the first caller on.
fn linked(members: &[Member]) -> Vec<Capture> {
    let parent = |at: usize| {
        let op = members[at].capture.parent_op_id.as_ref()?;
        members.iter().position(|member| member.capture.op_id == *op).filter(|p| *p != at)
    };
    let mut captures: Vec<Capture> = members.iter().map(|m| m.capture.clone()).collect();
    let (roots, mut left): (BTreeSet<usize>, BTreeSet<usize>) =
        (0..members.len()).partition(|at| parent(*at).is_none());
    let mut callers = VecDeque::from_iter(roots);
    while let Some(caller) = callers.pop_front() {
        let hops: Vec<usize> =
            left.iter().copied().filter(|at| parent(*at) == Some(caller)).collect();
        for hop in hops {
            left.remove(&hop);
            callers.push_back(hop);
            if let Ok([caller, hop]) = captures.get_disjoint_mut([caller, hop]) {
                reproit_engine::link(caller, hop);
            }
        }
    }
    captures
}

async fn replay_once(trace: &TraceId, members: &[Member], runs: &[Run]) -> Result<TraceRun> {
    let ops: HashMap<_, _> = members.iter().map(|m| (&m.capture.op_id, m.name.as_str())).collect();
    let caller = |m: &Member| m.capture.parent_op_id.as_ref().and_then(|p| ops.get(p).copied());
    let parent = |m: &Member| {
        let op = m.capture.parent_op_id.as_ref();
        members.iter().find(|p| Some(&p.capture.op_id) == op)
    };
    // Held until every app has ended.
    let leases = lease_ports(members.len())?;
    let ports: Vec<u16> = leases.iter().map(AppPort::number).collect();
    let routes: Arc<[Route]> = members
        .iter()
        .zip(&ports)
        .filter(|(member, _)| caller(member).is_some_and(|c| c != member.name))
        .filter_map(|(member, port)| parent(member).map(|p| route_of(member, p, *port)))
        .collect::<Result<_>>()?;
    let mut started = Vec::new();
    let first_job = members.iter().position(|m| m.capture.is_job());
    for (i, (member, port)) in members.iter().zip(&ports).enumerate() {
        if first_job == Some(i)
            && let Err(err) = all_ready(&mut started).await
        {
            return Err(stop_all(started, err).await);
        }
        match Service::start(&member.project, runs[i].clone(), Arc::clone(&routes), *port).await {
            Ok(service) => started.push(service),
            Err(err) => return Err(stop_all(started, err).await),
        }
    }
    if first_job.is_none()
        && let Err(err) = all_ready(&mut started).await
    {
        return Err(stop_all(started, err).await);
    }
    // Roots first: a hop gets its request only while a root runs.
    let is_hop = |m: &Member| routes.iter().any(|r| r.op == m.capture.op_id);
    let mut outcomes: Vec<_> = members.iter().map(|_| None).collect();
    for ((service, member), slot) in started.iter_mut().zip(members).zip(&mut outcomes) {
        if !is_hop(member) {
            *slot = Some(service.drive().await);
        }
    }
    for ((service, member), slot) in started.iter_mut().zip(members).zip(&mut outcomes) {
        if is_hop(member) {
            *slot = Some(service.hop_outcome().await);
        }
    }
    // Another process that took a port can answer for its service, so the outcome says nothing.
    for i in 0..started.len() {
        if started[i].lost_port_race().await {
            let err = port_taken(anyhow::anyhow!("service {} lost its port", members[i].name));
            return Err(stop_all(started, err).await);
        }
    }
    let mut reports = Vec::new();
    let mut services = started.into_iter().zip(outcomes);
    while let Some((service, outcome)) = services.next() {
        let mut report = match service.finish(outcome.unwrap_or(Ok(None))).await {
            Ok(report) => report,
            Err(err) => return Err(stop_all(services.map(|(s, _)| s).collect(), err).await),
        };
        // A tail-flushed success is the evidence that the failing hop got. Fixing the service
        // changes its response on purpose, so a changed 2xx response is not a regression here.
        let answered = report.status.is_some_and(|s| (200..300).contains(&s));
        let changed = report.result == Verdict::Regression;
        if report.kind == Kind::Success && answered && report.error.is_none() && changed {
            report.result = Verdict::Fixed;
        }
        save_proof(&members[reports.len()].project, &report);
        reports.push(report);
    }
    Ok(summary(trace, members, &reports, caller))
}

/// Waits until every service listens.
async fn all_ready(started: &mut [Service]) -> Result<()> {
    for service in started {
        if let Err(err) = service.ready().await {
            return Err(if service.lost_port_race().await { port_taken(err) } else { err });
        }
    }
    Ok(())
}

/// Stops the services that started, so that no app outlives the command, and keeps `err`.
async fn stop_all(started: Vec<Service>, err: anyhow::Error) -> anyhow::Error {
    for service in started {
        let _ = service.finish(Ok(None)).await;
    }
    err
}

fn summary<'a>(
    trace: &TraceId,
    members: &'a [Member],
    reports: &[Report],
    caller: impl Fn(&'a Member) -> Option<&'a str>,
) -> TraceRun {
    let verdict = [Verdict::Diverged, Verdict::StillFails, Verdict::Regression]
        .into_iter()
        .find(|v| reports.iter().any(|r| r.result == *v))
        .unwrap_or(Verdict::Fixed);
    let sockets: u64 = reports.iter().map(|r| r.upstream_sockets).sum();
    let mut lines = vec![format!(
        "{} ({} services, upstream_sockets {sockets})",
        verdict.name(),
        members.len()
    )];
    let mut services = Vec::new();
    for (member, report) in members.iter().zip(reports) {
        let from = caller(member).unwrap_or("client");
        let status = report.status.map_or("no response".to_owned(), |s| s.to_string());
        let shown = label(report.name.as_deref(), &report.id);
        let result = output::verdict_text(report);
        lines.push(format!("{from} -> {}: {status} -> {result}  capture {shown}", member.name));
        let passed = matches!(report.result, Verdict::Fixed | Verdict::NotCalled);
        let noted = report.queue.is_some() || !report.transaction_equivalents.is_empty();
        if !passed || report.warning.is_some() || noted {
            lines.push(format!("  {}", output::report_text(report)));
        }
        services.push(json!({"service": member.name, "caller": from, "report": report}));
    }
    let json = json!({"result": verdict, "trace_id": trace, "upstream_sockets": sockets,
        "services": services});
    let (trace, summary) = (trace.clone(), lines.join("\n"));
    let proofs = reports
        .iter()
        .map(|r| (r.reproduced || r.proof.proven).then(|| r.proof.fingerprint.clone()));
    let proofs = proofs.collect();
    let transaction_notes = reports.iter().map(output::transaction_notes).collect();
    TraceRun { trace, verdict, json, summary, upstream_sockets: sockets, transaction_notes, proofs }
}

#[cfg(test)]
mod tests {
    use reproit_record::{Body, Call, Effect, Reply};

    use super::default_port;

    fn get(url: &str) -> Effect {
        let call = Call::Http {
            method: "GET".into(),
            url: url.into(),
            headers: vec![],
            body: Body::default(),
        };
        let reply =
            Reply::Http { status: 200, headers: vec![], body: Body::default(), trailers: vec![] };
        Effect::new(call, reply)
    }

    #[test]
    fn host_header_without_port_takes_the_default_of_the_parent_scheme() {
        let https = [get("https://billing.internal/pay?x=1")];
        let http = [get("http://Billing.internal/pay")];
        assert_eq!(default_port("billing.internal", &https), 443);
        assert_eq!(default_port("billing.internal", &http), 80);
        assert_eq!(default_port("other.internal", &https), 80);
        let v6 = [get("https://[::1]/pay")];
        assert_eq!(default_port("::1", &v6), 443);
    }
}
