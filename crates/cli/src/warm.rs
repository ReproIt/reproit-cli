//! `reproit check --warm`: each worker starts the app once and replays many captures in it.
//!
//! A process that served other requests has a state that a new one has not. It can skip a read
//! that it keeps the reply of, and then a defect behind that read does not show. So a warm replay
//! gives one result only: a pass in which the app made every recorded call. Each other capture
//! gets its result from a cold replay, in a new process.
//!
//! An SDK that can fork (Python on Unix) also runs each request in a child of the process that
//! just started, so that no request sees the state of another one.

mod client;
mod host;
mod plan;

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use reproit_engine::CheckReport;
use reproit_record::{Capture, CaptureId};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::check::Run;
use crate::replay::save_proof;
use crate::tally::Checked;
use host::{Host, Why};
use plan::Plan;

/// The captures that each worker opens ahead of their replay.
const AHEAD: usize = 4;

type Loading = JoinHandle<Result<Capture>>;

/// How the checks of one run got their results.
#[derive(Debug, Default)]
pub struct Stats {
    processes: usize,
    warm: usize,
    cold: BTreeMap<Why, usize>,
    /// Passed in a new process only, so the app can keep state that breaks a later request.
    only_cold: usize,
}

impl Stats {
    fn count(&self, why: Why) -> usize {
        self.cold.get(&why).copied().unwrap_or_default()
    }

    fn all_cold(&self) -> usize {
        self.cold.values().sum()
    }

    #[must_use]
    pub fn json(&self) -> Value {
        json!({"processes": self.processes, "warm": self.warm, "cold": {
            "unsupported": self.count(Why::Unsupported),
            "skipped_call": self.count(Why::SkippedCall),
            "not_passed": self.count(Why::NotPassed),
            "app_exited": self.count(Why::Exited),
            "hidden_defect": self.count(Why::Hidden),
        }, "passed_only_cold": self.only_cold})
    }

    #[must_use]
    pub fn line(&self) -> String {
        let mut line = format!(
            "warm: {} of {} checks passed in {} shared app processes",
            self.warm,
            self.warm + self.all_cold(),
            self.processes
        );
        if self.all_cold() > 0 {
            let _ = write!(
                line,
                ". {} got the result of a new process ({} skipped a recorded call, {} did not \
                 pass, {} ended the process, {} cannot share one)",
                self.all_cold(),
                self.count(Why::SkippedCall),
                self.count(Why::NotPassed),
                self.count(Why::Exited),
                self.count(Why::Unsupported)
            );
        }
        if self.count(Why::Hidden) > 0 {
            let _ = write!(
                line,
                "\nWARNING: a check failed in a new process and passed in one that served other \
                 requests, so {} checks ran again in a new process",
                self.count(Why::Hidden)
            );
        }
        if self.only_cold > 0 {
            let _ = write!(
                line,
                "\nWARNING: {} checks failed in a process that served other requests and passed in \
                 a new one. The app can keep state from one request to the next",
                self.only_cold
            );
        }
        line
    }
}

struct Done {
    index: usize,
    group: usize,
    checked: (Checked, CheckReport),
    /// `None` for a warm result.
    cold: Option<Why>,
}

/// What every worker of one run shares.
struct Pool {
    run: Arc<Run>,
    ids: Vec<CaptureId>,
    plan: Plan,
}

/// Replays `ids` with `workers` at once and gives the results in the order of `ids`.
///
/// # Errors
/// A worker stopped without a result for one of its captures.
pub(crate) async fn run(
    run: &Arc<Run>,
    ids: &[CaptureId],
    workers: usize,
) -> Result<(Vec<(Checked, CheckReport)>, Stats)> {
    let plan = Plan::of(run, ids).await;
    let pool = Arc::new(Pool { run: Arc::clone(run), ids: ids.to_vec(), plan });
    let (send, mut receive) = mpsc::channel(workers.max(1));
    // Dropping the set ends the workers, and with them their apps.
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..workers.min(ids.len()) {
        tasks.spawn(Arc::clone(&pool).work(send.clone()));
    }
    drop(send);
    let mut results: Vec<Option<Done>> = ids.iter().map(|_| None).collect();
    while let Some(done) = receive.recv().await {
        let index = done.index;
        results[index] = Some(done);
    }
    let mut stats = Stats::default();
    while let Some(started) = tasks.join_next().await {
        stats.processes += started.context("a worker stopped")?;
    }
    let results: Option<Vec<Done>> = results.into_iter().collect();
    let results = results.context("a check has no result")?;
    // Here and not in the workers: each of them can have passed a capture of the group before one
    // of them found that the group hides a defect.
    let results: Vec<Done> = stream::iter(results)
        .map(|done| pool.confirm(done))
        .buffered(workers.max(1))
        .collect()
        .await;
    for done in &results {
        match done.cold {
            None => stats.warm += 1,
            Some(why) => {
                *stats.cold.entry(why).or_default() += 1;
                stats.only_cold += usize::from(why == Why::NotPassed && done.checked.0.passed());
            }
        }
    }
    Ok((results.into_iter().map(|done| done.checked).collect(), stats))
}

impl Pool {
    /// Works on one group after the other. Returns how many shared processes it started.
    async fn work(self: Arc<Self>, send: mpsc::Sender<Done>) -> usize {
        let mut started = 0;
        while let Some(group) = self.plan.join() {
            let (mut host, mut ahead) = (Host::default(), VecDeque::<(usize, Loading)>::new());
            // A warm pass counts when the process still runs at the next capture.
            let mut held = None;
            loop {
                while ahead.len() < AHEAD
                    && let Some(index) = self.plan.next(group)
                {
                    let (run, id) = (Arc::clone(&self.run), self.ids[index].clone());
                    let load = async move { run.load(id, |_, capture| Ok(capture)).await };
                    ahead.push_back((index, tokio::spawn(load)));
                }
                let Some((index, loading)) = ahead.pop_front() else { break };
                let loaded = loading.await.map_err(anyhow::Error::from).flatten();
                let (checked, cold) = self.check(&mut host, group, index, loaded).await;
                let before = held.replace(Done { index, group, checked, cold });
                if !self.settle(&mut host, before, &send).await {
                    break;
                }
            }
            host.stop().await;
            self.settle(&mut host, held, &send).await;
            started += host.started;
        }
        started
    }

    async fn check(
        &self,
        host: &mut Host,
        group: usize,
        index: usize,
        loaded: Result<Capture>,
    ) -> ((Checked, CheckReport), Option<Why>) {
        let (run, id) = (&self.run, &self.ids[index]);
        let capture = match loaded {
            Ok(capture) if self.plan.is_shared(group) => capture,
            loaded => return (run.cold(id, loaded).await, Some(Why::Unsupported)),
        };
        let why = match host.replay(run, &capture).await {
            Ok(report) => {
                save_proof(&run.project, &report);
                return (run.checked(id, Ok(report)), None);
            }
            Err(why) => why,
        };
        let checked = run.cold(id, Ok(capture.clone())).await;
        if why == Why::NotPassed && checked.0.passed() {
            host.strike().await;
        } else if why == Why::NotPassed && self.is_hidden(host, index, capture).await {
            self.plan.unshare(group);
        }
        (checked, Some(why))
    }

    /// True when `capture`, which failed in a new process, passes in one that served other
    /// requests. Then the state of the process hides the defect, such as one in the first request
    /// of a process, and it can hide it for the other captures of the group too.
    async fn is_hidden(&self, host: &mut Host, index: usize, mut capture: Capture) -> bool {
        // A new op, because frames of the failed replay can still come.
        let Ok(op_id) = format!("again{index}").try_into() else { return false };
        capture.op_id = op_id;
        host.passes_again(&self.run, &capture).await
            // A check that fails only at times says nothing about the process.
            && !self.run.cold(&self.ids[index], Ok(capture)).await.0.passed()
    }

    /// Sends the result of a capture, after a cold replay when the process ended behind a warm
    /// pass. False when nobody waits for results.
    async fn settle(&self, host: &mut Host, done: Option<Done>, send: &mpsc::Sender<Done>) -> bool {
        let exited = host.take_exited();
        let Some(mut done) = done else { return true };
        if exited && done.cold.is_none() {
            done = self.again(done, Why::Exited).await;
        }
        send.send(done).await.is_ok()
    }

    /// A warm pass of a group that hides a defect needs a new process.
    async fn confirm(&self, done: Done) -> Done {
        if done.cold.is_some() || self.plan.is_shared(done.group) {
            return done;
        }
        self.again(done, Why::Hidden).await
    }

    async fn again(&self, done: Done, why: Why) -> Done {
        let id = &self.ids[done.index];
        let loaded = self.run.load(id.clone(), |_, capture| Ok(capture)).await;
        Done { checked: self.run.cold(id, loaded).await, cold: Some(why), ..done }
    }
}
