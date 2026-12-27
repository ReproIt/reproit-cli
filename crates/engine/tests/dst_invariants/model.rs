//! What the engine must do with a plan, from the tables of docs/protocol.md ("Attribution in
//! record mode", "Waiting and ending", "Connection close") and who really made each call.

use std::collections::BTreeSet;

use reproit_proxy::Attribution;
use reproit_record::SkipReason;

use crate::dst_op;
use crate::plan::{Done, Event, Op, Plan, Role};

/// "The engine waits at most 1 s for it."
const WAIT_MS: u64 = 1_000;
/// The step in which the engine looks for late replies of a crashed process.
const POLL_MS: u64 = 10;

/// The end of an ended op. A capture holds these call IDs, in the order of their replies.
#[derive(Debug, PartialEq, Eq)]
pub enum Fate {
    /// A success that nobody asked to keep.
    Unwanted,
    Captured {
        effects: Vec<usize>,
        boot: Vec<usize>,
    },
    Ambiguous,
    /// A call is missing, or there is too much of them.
    Incomplete,
    AtStop,
}

#[derive(Default)]
struct Track {
    started: bool,
    /// When the op stops to take calls.
    left: Option<u64>,
    /// When its capture is made, after the wait for late replies.
    sealed: u64,
    calls: Vec<usize>,
    ambiguous: bool,
    lost: bool,
}

pub struct Model<'a> {
    plan: &'a Plan,
    /// When each call was done, with the position in the plan. `None` is never.
    done: Vec<Option<(u64, usize)>>,
    ops: Vec<Track>,
    boot: Vec<usize>,
    stopped: Option<u64>,
    pub unattributed: u64,
    pub ambiguous_calls: u64,
}

impl<'a> Model<'a> {
    pub fn new(plan: &'a Plan) -> Self {
        let mut done = vec![None; plan.calls.len()];
        for (position, (at, event)) in plan.events.iter().enumerate() {
            if let Event::Done(call) = event {
                done[*call] = Some((*at, position));
            }
        }
        let ops = plan.ops.iter().map(|_| Track::default()).collect();
        let (unattributed, ambiguous_calls) = (0, 0);
        Self { plan, done, ops, boot: vec![], stopped: None, unattributed, ambiguous_calls }
    }

    fn open(&self, at: u64, ignored: bool) -> BTreeSet<usize> {
        let is_open = |op: &usize| {
            let track = &self.ops[*op];
            track.started
                && track.left.is_none_or(|left| at < left)
                && (self.plan.ops[*op].role == Role::Ignored) == ignored
        };
        (0..self.ops.len()).filter(is_open).collect()
    }

    /// The last reply that the calls of `ops` still wait for at `at`. `None`: no call waits.
    fn last_reply(&self, ops: &[usize], at: u64) -> Option<u64> {
        let calls = ops.iter().flat_map(|op| &self.ops[*op].calls);
        calls.map(|call| self.done[*call].map_or(u64::MAX, |(t, _)| t)).filter(|t| *t > at).max()
    }

    /// Takes the next event. For a call, it says where the call must go.
    pub fn step(&mut self, at: u64, event: Event) -> Option<Attribution> {
        match event {
            Event::Start(op) => self.ops[op].started = true,
            Event::Call(call) => return Some(self.attribute(at, call)),
            Event::Done(_) => {}
            Event::End(op) => {
                let last = self.last_reply(&[op], at);
                let track = &mut self.ops[op];
                track.left = Some(at);
                track.sealed = last.map_or(at, |last| last.min(at + WAIT_MS));
            }
            Event::Crash(process) => {
                let mut open = self.open(at, false);
                open.retain(|op| self.plan.ops[*op].process == process);
                let open: Vec<usize> = open.into_iter().collect();
                // The ops of the process end together, when the last of them has its replies.
                let wait = self.last_reply(&open, at).map_or(0, |last| (last - at).min(WAIT_MS));
                let sealed = at + wait.next_multiple_of(POLL_MS);
                for op in open {
                    (self.ops[op].left, self.ops[op].sealed) = (Some(sealed), sealed);
                }
                for op in self.open(at, true) {
                    if self.plan.ops[op].process == process {
                        self.ops[op].left = Some(at);
                    }
                }
            }
            Event::StopSignal => self.stopped = Some(at),
            Event::LostAll => {
                for track in &mut self.ops {
                    let ended = track.left.is_some() && at > track.sealed;
                    track.lost |= track.started && !ended;
                }
            }
        }
        None
    }

    fn attribute(&mut self, at: u64, id: usize) -> Attribution {
        let call = &self.plan.calls[id];
        let (open, ignored) = (self.open(at, false), self.open(at, true));
        if let Some(op) = call.by.filter(|_| call.tagged) {
            if open.contains(&op) {
                self.ops[op].calls.push(id);
                return Attribution::Op(dst_op(op));
            }
            self.unattributed += u64::from(!ignored.contains(&op));
            return Attribution::Dropped;
        }
        if open.is_empty() {
            let requests = |(op, track): (&Op, &Track)| track.started && op.role != Role::Ignored;
            let boots = !self.plan.ops.iter().zip(&self.ops).any(requests);
            if boots && ignored.is_empty() {
                self.boot.push(id);
                return Attribution::Boot;
            }
            self.unattributed += u64::from(ignored.is_empty());
            return Attribution::Dropped;
        }
        if open.len() == 1 && ignored.is_empty() {
            // Only the code of an open op makes an untagged call in this suite.
            let op = call.by.expect("no boot call after the first request");
            assert!(open.contains(&op), "the plan holds a call that nobody can own");
            self.ops[op].calls.push(id);
            return Attribution::Op(dst_op(op));
        }
        for op in open {
            self.ops[op].ambiguous = true;
        }
        self.ambiguous_calls += 1;
        Attribution::Dropped
    }

    /// The calls of `ids` that were recorded before `sealed`, in the order of their replies.
    fn recorded(&self, ids: &[usize], sealed: u64) -> Vec<usize> {
        let in_time = |id: &usize| {
            let recorded = self.plan.calls[*id].done == Done::Recorded;
            self.done[*id].filter(|(t, _)| recorded && *t <= sealed).map(|(_, order)| (order, *id))
        };
        let mut all: Vec<_> = ids.iter().filter_map(in_time).collect();
        all.sort_unstable();
        all.into_iter().map(|(_, id)| id).collect()
    }

    pub fn fate(&self, id: usize) -> Fate {
        let (op, track) = (&self.plan.ops[id], &self.ops[id]);
        let crashed = op.outcome.is_none();
        if op.role == Role::Ignored {
            return Fate::Unwanted;
        }
        if crashed && self.stopped.is_some_and(|at| at < track.sealed) {
            return Fate::AtStop;
        }
        if let Some(outcome) = op.outcome.as_ref().filter(|o| !o.is_failure()) {
            let ok = outcome.response.is_some() && (200..300).contains(&outcome.status);
            if !ok || !self.plan.sampling {
                return Fate::Unwanted;
            }
        }
        if track.ambiguous {
            return Fate::Ambiguous;
        }
        // A process that crashed got no reply either, so its capture may lack that call.
        let misses = track.calls.iter().any(|call| {
            let late = self.done[*call].is_none_or(|(t, _)| t > track.sealed);
            match self.plan.calls[*call].done {
                Done::Lost => !late || !crashed,
                Done::Unanswered => !crashed,
                Done::Recorded | Done::Released => late && !crashed,
            }
        });
        let effects = self.recorded(&track.calls, track.sealed);
        let boot = self.recorded(&self.boot, track.sealed);
        // A prepare is also in `support`.
        let prepares = effects.iter().filter(|call| self.plan.calls[**call].is_prepare).count();
        let count = effects.len() + boot.len() + prepares;
        let skipped =
            matches!(op.role, Role::Skipped(SkipReason::TooLarge | SkipReason::Unreadable));
        if skipped || misses || track.lost || count > self.plan.max_effects {
            return Fate::Incomplete;
        }
        Fate::Captured { effects, boot }
    }
}
