//! Seeded schedules of the recorder and the replayer. Each seed plans up to 16 overlapping
//! requests with late, lost, and ambiguous calls, runs the plan in virtual time against the real
//! `Recorder`, `Store`, and `Replayer`, and compares every capture with an independent model:
//!
//! - No effect of one op is ever in the capture of another.
//! - An op whose late reply comes in the wait of the engine has it in its capture. An op that
//!   misses a call has no capture.
//! - A capture replays: each call gets its own recorded reply, and a startup call and a call of
//!   the request never stand in for each other.
//!
//! See `crates/record/tests/dst/mod.rs` for how to run more seeds or one seed.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use reproit_engine::{Cipher, Control, RecordStats, Recorder, Redactor, Sink, Store};
use reproit_proxy::Hub;
use reproit_record::{
    Body, Capture, CaptureStatus, Effect, HttpRequest, Kind, Limits, OpId, Ticks, TraceLink,
};
use tokio::time::Instant;

#[path = "../../record/tests/dst/mod.rs"]
mod dst;
#[path = "dst_invariants/fixed.rs"]
mod fixed;
#[path = "dst_invariants/model.rs"]
mod model;
#[path = "dst_invariants/plan.rs"]
mod plan;
#[path = "dst_invariants/replay.rs"]
mod replay;

use model::{Fate, Model};
use plan::{Call, Done, Event, Plan, Role};

/// Seeds that once found a bug: a sampled success over the limits counted as a drop.
const REGRESSIONS: &[u64] = &[75, 417];

const PROBE: &str = "/health";

#[test]
fn every_schedule_gives_only_whole_captures_of_one_op() {
    dst::run("-p reproit-engine --test dst_invariants every_schedule", REGRESSIONS, |rng| {
        let plan = Plan::new(rng);
        let captures = check(&plan);
        for capture in captures.values() {
            replay::check(rng, capture);
        }
    });
}

fn dst_op(op: usize) -> OpId {
    OpId::try_from(format!("op{op}")).unwrap()
}

/// A folder of one seed, which goes away with it, also after a failed assert.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let mut tag = [0; 8];
        reproit_engine::os_random(&mut tag);
        Self(std::env::temp_dir().join(format!("reproit-dst-{:016x}", u64::from_le_bytes(tag))))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `plan` and checks its captures and counters. Returns the captures by op.
fn check(plan: &Plan) -> BTreeMap<usize, Capture> {
    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build();
    let (folder, mut model) = (Folder::new(), Model::new(plan));
    let (captures, stats) = runtime.unwrap().block_on(run(plan, &mut model, &folder));
    let mut found: BTreeMap<OpId, Capture> = BTreeMap::new();
    for capture in captures {
        let twice = found.insert(capture.op_id.clone(), capture);
        assert!(twice.is_none(), "two captures of one op in {plan}");
    }
    let mut want =
        RecordStats { dropped_unattributed: model.unattributed, ..RecordStats::default() };
    let mut kept = BTreeMap::new();
    for (id, op) in plan.ops.iter().enumerate() {
        let (fate, capture) = (model.fate(id), found.remove(&dst_op(id)));
        let shown = || format!("op{id} must be {fate:?} in {plan}");
        want.ops_started += u64::from(op.role != Role::Ignored);
        want.ignored_requests += u64::from(op.role == Role::Ignored);
        want.dropped_at_stop += u64::from(fate == Fate::AtStop);
        let counts = op.outcome.as_ref().is_none_or(reproit_record::Outcome::is_failure);
        let tracked = op.role != Role::Ignored && fate != Fate::AtStop;
        want.crashed += u64::from(op.outcome.is_none() && tracked);
        match &fate {
            Fate::Ambiguous => want.dropped_ambiguous += u64::from(counts),
            Fate::Incomplete => want.dropped_incomplete += u64::from(counts),
            Fate::Captured { effects, boot } => {
                want.captures += 1;
                want.sampled_success += u64::from(!counts);
                let capture = capture.unwrap_or_else(|| panic!("no capture: {}", shown()));
                assert_whole(plan, id, &capture, (effects, boot), &shown);
                kept.insert(id, capture);
                continue;
            }
            Fate::Unwanted | Fate::AtStop => {}
        }
        assert!(capture.is_none(), "a capture that must not be: {}\n{capture:#?}", shown());
    }
    assert!(found.is_empty(), "captures of no op: {found:#?}");
    assert_eq!(stats.ambiguous_by_protocol.values().sum::<u64>(), model.ambiguous_calls);
    // The two reasons can both be true of one op, and either counter is right then.
    let lost = stats.dropped_incomplete + stats.dropped_too_large;
    let by_protocol = BTreeMap::new();
    let stats = RecordStats {
        dropped_incomplete: lost,
        dropped_too_large: 0,
        ambiguous_by_protocol: by_protocol,
        ..stats
    };
    assert_eq!(stats, want, "{plan}");
    kept
}

fn assert_whole(
    plan: &Plan,
    op: usize,
    capture: &Capture,
    (effects, boot): (&[usize], &[usize]),
    shown: &dyn Fn() -> String,
) {
    let json = String::from_utf8(capture.to_json().unwrap()).unwrap();
    for (id, call) in plan.calls.iter().enumerate() {
        let foreign = call.by.is_some_and(|by| by != op);
        let mark = plan::marker(call.by, id);
        assert!(!foreign || !json.contains(&mark), "holds {mark} of another op: {}", shown());
    }
    let of = |ids: &[usize]| ids.iter().map(|id| plan.calls[*id].effect.clone()).collect();
    let (effects, boot): (Vec<Effect>, Vec<Effect>) = (of(effects), of(boot));
    assert_eq!(capture.effects, effects, "effects: {}", shown());
    assert_eq!(capture.boot, boot, "boot: {}", shown());
    let outcome = &plan.ops[op].outcome;
    let status =
        if outcome.is_none() { CaptureStatus::ProcessCrashed } else { CaptureStatus::Failed };
    let failure = outcome.as_ref().is_none_or(reproit_record::Outcome::is_failure);
    let kind = if failure { Kind::Failure } else { Kind::Success };
    assert_eq!((capture.status, capture.kind), (status, kind), "{}", shown());
}

/// Runs the events at their virtual times. Everything is in the store when this returns.
async fn run(plan: &Plan, model: &mut Model<'_>, folder: &Folder) -> (Vec<Capture>, RecordStats) {
    let store = Arc::new(Store::new(Sink::Local { dir: folder.0.clone() }, Cipher::generate()));
    let limits = Limits { max_effects: plan.max_effects, ..Limits::DEFAULT };
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), limits);
    recorder.set_ignore_paths(vec![PROBE.to_owned()]);
    if plan.sampling {
        recorder.set_sample_success(Duration::from_secs(3_600));
    }
    let base = Instant::now();
    let mut sent = BTreeMap::new();
    let mut open: Vec<usize> = Vec::new();
    for (at, event) in &plan.events {
        tokio::time::sleep_until(base + Duration::from_millis(*at)).await;
        let want = model.step(*at, *event);
        match *event {
            Event::Start(op) => {
                open.push(op);
                start(&recorder, plan, op);
            }
            Event::Call(id) => {
                let call = &plan.calls[id];
                let tag = call.by.filter(|_| call.tagged).map(dst_op);
                let got = recorder.attribute(call.effect.call.protocol(), tag.as_ref());
                assert_eq!(Some(&got), want.as_ref(), "call {id} of {:?} in {plan}", call.by);
                sent.insert(id, got);
            }
            Event::Done(id) => {
                let Call { effect, done, .. } = &plan.calls[id];
                let to = sent.remove(&id).expect("a call is done once");
                match done {
                    Done::Recorded => recorder.record(to, effect.clone(), false),
                    Done::Released => recorder.release(to),
                    Done::Unanswered => recorder.release_unanswered(to),
                    Done::Lost => recorder.release_lost(to),
                }
            }
            Event::End(op) => {
                open.retain(|o| *o != op);
                let outcome = plan.ops[op].outcome.clone().expect("an op that ends");
                recorder.end(dst_op(op), outcome, Ticks::default());
            }
            Event::Crash(process) => {
                let of = |op: &mut usize| plan.ops[*op].process == process;
                let ops: Vec<OpId> = open.extract_if(.., of).map(dst_op).collect();
                let recorder = Arc::clone(&recorder);
                // The control server awaits it on the task of the closed connection.
                tokio::spawn(async move { recorder.closed(ops).await });
            }
            Event::StopSignal => recorder.stopping(),
            Event::LostAll => recorder.lost(),
        }
    }
    assert!(open.is_empty(), "the plan leaves ops open: {plan}");
    recorder.settle(Duration::from_secs(5)).await;
    recorder.flush().await;
    let mut captures = Vec::new();
    for id in store.list().await.unwrap() {
        captures.push(store.load(&id).await.unwrap());
    }
    (captures, recorder.stats())
}

fn start(recorder: &Recorder, plan: &Plan, op: usize) {
    let role = plan.ops[op].role;
    // Each request has its own route, because sampling keeps one success per route.
    let target = if role == Role::Ignored { PROBE.to_owned() } else { format!("/route{op}") };
    if let Role::Skipped(reason) = role {
        recorder.skip(dst_op(op), &target, reason);
        return;
    }
    let (method, headers, body) = ("GET".to_owned(), Vec::new(), Body::default());
    let request = HttpRequest { method, target, headers, body };
    recorder.start(dst_op(op), request, TraceLink::default());
}
