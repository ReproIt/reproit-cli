//! Seeded races of a `start` with the first calls of its op. Each shim sends its frames in order,
//! and the engine reads them at any later moment, so a handler that does not wait can make its
//! calls, get the replies, and fail before the engine has read its `start`.
//!
//! - A capture holds each call of its own op and no call of another op, also when some calls have
//!   no tag.
//! - When each call has a tag, each failed op has a capture and nothing is dropped.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use reproit_engine::{Cipher, Control, Recorder, Redactor, Sink, Store};
use reproit_proxy::{Attribution, Hub};
use reproit_record::{
    Body, Call, Effect, EngineMsg, HttpRequest, Limits, OpId, Outcome, Protocol, Reply, Ticks,
    TraceLink,
};

#[path = "../../record/tests/dst/mod.rs"]
mod dst;
use dst::Rng;

/// Calls that the engine saw before the `start` of their op, in all seeds.
static EARLY: AtomicU64 = AtomicU64::new(0);

enum Frame {
    Start { op: usize, no_wait: Option<bool> },
    End { op: usize },
}

/// Both ends of one control connection, and the frames between them.
#[derive(Default)]
struct Shim {
    /// What the last reply said, once the engine has given a permission.
    no_wait: Option<bool>,
    frames: VecDeque<Frame>,
    replies: VecDeque<(usize, bool)>,
    /// The engine side: this connection has the permission.
    held: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Waits,
    Runs,
    Calls,
    Done,
}

struct Op {
    shim: usize,
    state: State,
    left: usize,
    fails: bool,
    known: bool,
    made: Vec<Effect>,
    sent: Option<Attribution>,
}

fn id(op: usize) -> OpId {
    format!("op{op}").try_into().unwrap()
}

fn effect(op: usize, call: usize) -> Effect {
    let text = |text: String| Body::Text(text);
    let args = vec![text("GET".into()), text(format!("op{op}-c{call}-"))];
    Effect::new(Call::Redis { args }, Reply::Redis { wire: text(format!("+op{op}-c{call}\r\n")) })
}

struct World {
    recorder: Arc<Recorder>,
    shims: Vec<Shim>,
    ops: Vec<Op>,
}

impl World {
    /// As an SDK does it: a handler waits unless the last reply let it go on.
    fn begin(&mut self, rng: &mut Rng) {
        let (op, shim) = (self.ops.len(), rng.below(self.shims.len()));
        let no_wait = self.shims[shim].no_wait;
        self.shims[shim].frames.push_back(Frame::Start { op, no_wait });
        let state = if no_wait == Some(true) { State::Runs } else { State::Waits };
        let (left, fails) = (rng.below(4), rng.chance(40));
        let (made, sent, known) = (Vec::new(), None, false);
        self.ops.push(Op { shim, state, left, fails, known, made, sent });
    }

    /// The next step of the code of `op`. Its frames and calls can overtake each other.
    fn step(&mut self, op: usize, tagged: bool) {
        let at = &mut self.ops[op];
        match at.state {
            State::Runs if at.left > 0 => {
                at.left -= 1;
                EARLY.fetch_add(u64::from(!at.known), Ordering::Relaxed);
                let tag = tagged.then(|| id(op));
                at.sent = Some(self.recorder.attribute(Protocol::Redis, tag.as_ref()));
                at.state = State::Calls;
            }
            State::Calls => {
                let done = effect(op, at.left);
                self.recorder.record(at.sent.take().unwrap(), done.clone(), false);
                at.made.push(done);
                at.state = State::Runs;
            }
            State::Runs => {
                at.state = State::Done;
                self.shims[at.shim].frames.push_back(Frame::End { op });
            }
            State::Waits | State::Done => {}
        }
    }

    /// The engine reads the next frame, as `serve_control` does.
    async fn read_frame(&mut self, shim: usize) {
        let recorder = &self.recorder;
        let shim = &mut self.shims[shim];
        match shim.frames.pop_front() {
            Some(Frame::Start { op, no_wait }) => {
                if no_wait == Some(false) && std::mem::take(&mut shim.held) {
                    recorder.waits_again();
                }
                let (method, target) = ("GET".to_owned(), format!("/route{op}"));
                let request =
                    HttpRequest { method, target, headers: vec![], body: Body::default() };
                let reply = recorder.start(id(op), request, TraceLink::default());
                assert_eq!(reply, EngineMsg::OK);
                if no_wait == Some(true) {
                    recorder.did_not_wait(&id(op), shim.held);
                }
                let allowed = recorder.may_not_wait(shim.held);
                shim.held |= allowed;
                shim.replies.push_back((op, allowed));
                self.ops[op].known = true;
            }
            Some(Frame::End { op }) => {
                let status = if self.ops[op].fails { 500 } else { 200 };
                recorder.end(id(op), Outcome::new(status, None), Ticks::default());
                recorder.flush().await;
            }
            None => {}
        }
    }

    fn read_reply(&mut self, shim: usize) {
        let shim = &mut self.shims[shim];
        let Some((op, allowed)) = shim.replies.pop_front() else { return };
        if allowed || shim.no_wait.is_some() {
            shim.no_wait = Some(allowed);
        }
        if self.ops[op].state == State::Waits {
            self.ops[op].state = State::Runs;
        }
    }
}

async fn check(rng: &mut Rng, dir: &std::path::Path) {
    let store = Arc::new(Store::new(Sink::Local { dir: dir.to_owned() }, Cipher::generate()));
    let recorder = Recorder::new(Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    let untagged = *rng.pick(&[0, 0, 1, 5, 40]);
    let (total, overlap) = (rng.between(4, 40), rng.between(1, 10));
    let shims = (0..rng.between(1, 3)).map(|_| Shim::default()).collect();
    let mut world = World { recorder: Arc::clone(&recorder), shims, ops: Vec::new() };
    loop {
        let open: Vec<usize> =
            (0..world.ops.len()).filter(|op| world.ops[*op].state != State::Done).collect();
        let started = world.ops.len() == total;
        let quiet = world.shims.iter().all(|s| s.frames.is_empty() && s.replies.is_empty());
        if started && open.is_empty() && quiet {
            break;
        }
        let shim = rng.below(world.shims.len());
        match rng.below(10) {
            0 | 1 if !started && open.len() < overlap => world.begin(rng),
            2..=6 if !open.is_empty() => {
                let op = *rng.pick(&open);
                world.step(op, !rng.chance(untagged));
            }
            7 | 8 => world.read_frame(shim).await,
            _ => world.read_reply(shim),
        }
    }
    recorder.flush().await;
    let mut captures = BTreeMap::new();
    for capture in store.list().await.unwrap() {
        let capture = store.load(&capture).await.unwrap();
        captures.insert(capture.op_id.clone(), capture);
    }
    for (op, at) in world.ops.iter().enumerate() {
        let capture = captures.remove(&id(op));
        assert!(at.fails || capture.is_none(), "op{op} did not fail");
        if let Some(capture) = capture {
            assert_eq!(capture.effects, at.made, "op{op} has exactly its own calls");
            assert_eq!(capture.request.target, format!("/route{op}"));
            assert_eq!(capture.boot, [] as [Effect; 0]);
        } else {
            assert!(!at.fails || untagged > 0, "the failure of op{op} has no capture");
        }
    }
    assert!(captures.is_empty());
    let stats = recorder.stats();
    assert_eq!((stats.sink_errors, stats.ops_started), (0, total as u64));
    if untagged == 0 {
        let dropped = stats.dropped_ambiguous + stats.dropped_incomplete;
        assert_eq!((dropped, stats.dropped_unattributed, stats.dropped_too_large), (0, 0, 0));
    }
}

#[test]
fn a_start_that_races_with_its_calls_never_mixes_ops() {
    let seeds = AtomicU64::new(0);
    dst::run("-p reproit-engine --test dst_no_wait a_start_that", &[], |rng| {
        seeds.fetch_add(1, Ordering::Relaxed);
        let dir = tempfile(rng);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(check(rng, &dir));
        let _ = std::fs::remove_dir_all(&dir);
    });
    let (early, seeds) = (EARLY.load(Ordering::Relaxed), seeds.load(Ordering::Relaxed));
    assert!(seeds < 100 || early > seeds, "only {early} early calls in {seeds} seeds");
}

fn tempfile(rng: &mut Rng) -> std::path::PathBuf {
    let tag = format!("reproit-no-wait-{}-{:016x}", std::process::id(), rng.next_u64());
    std::env::temp_dir().join(tag)
}
