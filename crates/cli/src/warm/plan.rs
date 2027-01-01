//! Which captures can share an app process, and which worker replays them.
//!
//! A process has one environment, and it starts once. So two captures share one only when a cold
//! replay gives their apps the same variables and the same recorded startup calls.

use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use futures_util::{StreamExt, stream};
use reproit_record::{Capture, CaptureId, Protocol};

use crate::appenv::{Addrs, calls_of, mongo_db, used_protocols};
use crate::check::Run;
use crate::queues::StandIns;
use crate::replay::replay_environment;

/// A worker starts one more process for a group that others work on only when this many captures
/// wait. The start of an app takes longer than the replay of a few captures.
const WORTH_A_START: usize = 8;

/// The captures that one process can serve.
struct Group {
    /// Indexes of the checks, in order.
    waiting: VecDeque<usize>,
    workers: usize,
    /// False for captures that need a process of their own.
    shared: bool,
}

/// The groups that still have work.
pub(super) struct Plan(Mutex<Vec<Group>>);

impl Plan {
    /// Reads each capture once to find its group. A capture that does not load is in the group of
    /// those that run cold, where the error becomes its result.
    pub(super) async fn of(run: &Arc<Run>, ids: &[CaptureId]) -> Self {
        let known = Arc::new(Mutex::new(HashMap::new()));
        let readers = std::thread::available_parallelism().map_or(1, usize::from);
        let keys: Vec<Option<String>> = stream::iter(ids.to_vec())
            .map(|id| {
                let (run, known) = (Arc::clone(run), Arc::clone(&known));
                async move { run.load(id, move |run, c| needs(run, &c, &known)).await.ok() }
            })
            .buffered(readers)
            .collect()
            .await;
        let (mut groups, mut places) = (Vec::<Group>::new(), HashMap::new());
        for (index, key) in keys.into_iter().enumerate() {
            let place = *places.entry(key.clone()).or_insert_with(|| {
                let waiting = VecDeque::new();
                groups.push(Group { waiting, workers: 0, shared: key.is_some() });
                groups.len() - 1
            });
            groups[place].waiting.push_back(index);
        }
        Self(Mutex::new(groups))
    }

    fn groups(&self) -> std::sync::MutexGuard<'_, Vec<Group>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives a free worker its next group. `None` when other workers finish the rest sooner.
    pub(super) fn join(&self) -> Option<usize> {
        let mut groups = self.groups();
        let most = |groups: &[Group], fits: &dyn Fn(&Group) -> bool| {
            let fitting = groups.iter().enumerate().filter(|(_, g)| fits(g));
            fitting.max_by_key(|(at, g)| (g.waiting.len(), usize::MAX - at)).map(|(at, _)| at)
        };
        let new = most(&groups, &|g| !g.waiting.is_empty() && g.workers == 0);
        let help =
            |g: &Group| !g.waiting.is_empty() && (!g.shared || g.waiting.len() >= WORTH_A_START);
        let at = new.or_else(|| most(&groups, &help))?;
        groups[at].workers += 1;
        Some(at)
    }

    /// From now on, each capture of `group` needs a process of its own.
    pub(super) fn unshare(&self, group: usize) {
        self.groups()[group].shared = false;
    }

    pub(super) fn is_shared(&self, group: usize) -> bool {
        self.groups()[group].shared
    }

    /// The next capture of `group`.
    pub(super) fn next(&self, group: usize) -> Option<usize> {
        self.groups()[group].waiting.pop_front()
    }
}

/// What the process of `capture` must have: the whole environment, for the same made-up addresses
/// for each capture, and the startup calls. An error for a job, which a new process starts.
fn needs(run: &Run, capture: &Capture, known: &Mutex<HashMap<String, String>>) -> Result<String> {
    anyhow::ensure!(!capture.is_job(), "a job needs its own process");
    let answers: Vec<_> = run.answers.keys().cloned().collect();
    let used = used_protocols(capture, &answers);
    let calls_redis = calls_of(capture, &answers).contains(&Protocol::Redis);
    let inputs = format!(
        "{:?}",
        (
            &capture.backend_env,
            &capture.timezone,
            capture.python_hash_seed,
            mongo_db(capture),
            &used,
            calls_redis
        )
    );
    let mut known = known.lock().unwrap_or_else(PoisonError::into_inner);
    let env = if let Some(env) = known.get(&inputs) {
        env.clone()
    } else {
        let bundle = run.project.interception()?.and_then(|(_, bundle)| bundle);
        let place = (&made_up_addrs(), Some(made_up_stand_ins()), 1);
        let used = (&*used, calls_redis);
        let env = replay_environment(&run.project, capture, used, place, bundle.as_deref())?;
        let env = format!("{env:?}");
        known.insert(inputs, env.clone());
        env
    };
    drop(known);
    Ok(format!("{env}{}", serde_json::to_string(&capture.boot)?))
}

fn made_up(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn made_up_stand_ins() -> StandIns {
    StandIns { redis: made_up(11), amqp: made_up(12) }
}

/// Each address has a port of its own, so two variables that differ stay different.
fn made_up_addrs() -> Addrs {
    Addrs {
        control: made_up(1),
        http: made_up(2),
        postgres: Some(made_up(3)),
        redis: Some(made_up(4)),
        mysql: Some(made_up(5)),
        mssql: Some(made_up(6)),
        mongodb: Some(made_up(7)),
        nats: Some(made_up(8)),
        amqp: Some(made_up(9)),
        kafka: Some(made_up(10)),
    }
}

#[cfg(test)]
mod tests {
    use super::{Group, Plan};

    fn plan(groups: &[(usize, bool)]) -> Plan {
        let group = |&(size, shared)| Group { waiting: (0..size).collect(), workers: 0, shared };
        Plan(std::sync::Mutex::new(groups.iter().map(group).collect()))
    }

    #[test]
    fn workers_take_new_groups_first_and_then_help_with_large_ones() {
        let plan = plan(&[(3, true), (100, true)]);
        assert_eq!(plan.join(), Some(1));
        assert_eq!(plan.join(), Some(0));
        assert_eq!(plan.join(), Some(1));
        for _ in 0..93 {
            plan.next(1).unwrap();
        }
        assert_eq!(plan.join(), None, "7 captures are not worth one more start");
    }

    #[test]
    fn every_worker_helps_with_cold_captures() {
        let plan = plan(&[(2, false)]);
        assert_eq!(plan.join(), Some(0));
        assert_eq!(plan.join(), Some(0));
        assert_eq!((plan.next(0), plan.next(0), plan.next(0)), (Some(0), Some(1), None));
        assert_eq!(plan.join(), None);
    }
}
