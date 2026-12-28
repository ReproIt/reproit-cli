//! Seeded runs of the replay verdict and of `reproit check` against Cloud. Each seed scripts an
//! app that can hang, cut, or reset its answer at any byte, and compares the verdict with the
//! rows of docs/protocol.md:
//!
//! - A replay without a whole answer is never `fixed`, `pass`, or `not_called`.
//! - A key that Cloud refuses never lets `check` exit 0, also with no kept checks.
//!
//! The app runs on a thread and speaks HTTP over loopback with the real `request::send`. The
//! real `Judge` and `Tally` give the verdict. A few plans also run with the real binary and an
//! app process. See `crates/record/tests/dst/mod.rs` for how to run more seeds or one seed.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use reproit_cli::judge::Judge;
use reproit_cli::replay::Report;
use reproit_cli::request;
use reproit_cli::tally::{self, Checked, Replayed, Tally};
use reproit_engine::{Hider, QueueHub, Redactor, Replayer};

mod common;
#[path = "../../record/tests/dst/mod.rs"]
mod dst;

#[path = "dst_replay/answer.rs"]
mod answer;
#[path = "dst_replay/app.rs"]
mod app;
#[path = "dst_replay/cloud.rs"]
mod cloud;
#[path = "dst_replay/fixed.rs"]
mod fixed;

#[path = "dst_replay/plan.rs"]
mod plan;
#[path = "dst_replay/process.rs"]
mod process;

use answer::Fate;
use app::Direct;
use plan::Plan;

/// Seeds that once found a bug: a hop that hangs, a cut answer with two codings, with a header
/// that is not UTF-8, and with many headers, and an interim response taken for the answer.
const REGRESSIONS: &[u64] = &[75, 65, 91, 166];

/// A hung app costs this much real time. A slow machine gives the same verdict: no answer.
const HANG_TIMEOUT: Duration = Duration::from_millis(15);
/// For everything that must come. Only a defect reaches it.
const PATIENCE: Duration = Duration::from_secs(60);

#[test]
fn only_a_whole_answer_passes() {
    dst::run("-p reproit-cli --test dst_replay only_a_whole", REGRESSIONS, |rng| {
        check(&Plan::new(rng));
    });
}

/// Runs `plan` and compares its verdict, exit code, and `check` line with the model.
fn check(plan: &Plan) {
    let report = replay(plan);
    let verdict = report.as_ref().ok().map(|report| report.result);
    let replayed = Replayed::Capture(report.map(Box::new).map_err(|err| format!("{err:#}")));
    let checked = [Checked { label: "x".to_owned(), replayed }];
    let (lines, (_, code)) = (tally::lines(&checked), Tally::of(&checked).result());
    if plan.never_answered() {
        assert_ne!(code, 0, "{verdict:?} without a whole answer: {plan}");
        assert!(!lines[0].starts_with("PASS"), "{lines:?} without a whole answer: {plan}");
    }
    assert_eq!(verdict, plan.expected(), "{lines:?}: {plan}");
    let want = plan.expected().map_or(2, reproit_cli::replay::Verdict::exit_code);
    assert_eq!(code, want, "{lines:?}: {plan}");
}

/// The listener of this worker thread. A new port for each seed would use up the ports of the
/// machine in a long soak, because a closed connection keeps its ports for some time.
fn listener() -> Arc<TcpListener> {
    thread_local! {
        static LISTENER: Arc<TcpListener> = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            Arc::new(listener)
        };
    }
    LISTENER.with(Arc::clone)
}

/// The next client, or `None` when the other side of `finished` is gone and no client waits. So a
/// client that cannot connect fails the seed and does not hang it.
fn accept(listener: &TcpListener, finished: &Receiver<()>) -> Option<TcpStream> {
    loop {
        let over = finished.try_recv() == Err(TryRecvError::Disconnected);
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return Some(stream);
            }
            Err(err) if err.kind() != ErrorKind::WouldBlock => panic!("{err}"),
            Err(_) if over => return None,
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// What `Service` does, with the app on a thread and no process.
fn replay(plan: &Plan) -> anyhow::Result<Report> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let capture = plan.capture.clone();
    let replayer = Replayer::new(capture.clone(), BTreeMap::new());
    let queue = QueueHub::new(replayer.clone());
    let judge = Judge {
        capture,
        diff: plan.diff,
        ignore_fields: Vec::new(),
        routed: plan.hop.is_some(),
        replayer: replayer.clone(),
        queue: queue.clone(),
        queue_vars: Vec::new(),
        hider: Arc::new(Hider::new(&Redactor::new(&[], &[]), &BTreeSet::new())),
        proof: reproit_cli::proof::Proof::default(),
    };
    let (op, request) = (plan.capture.op_id.clone(), plan.capture.request.clone());
    let mut engine = Direct { replayer, queue, op, request };
    // The app has done all it does by now, so no `end` can still be on its way.
    let ended = |judge: &Judge| {
        let wait = if plan.end.is_some() { PATIENCE } else { Duration::ZERO };
        runtime.block_on(judge.replayer.wait_end(wait))
    };
    let outcome = if plan.hop.is_some() {
        app::hop(plan, &mut engine);
        let ended = if plan.hop == Some(true) { ended(&judge) } else { None };
        judge.hop(ended)
    } else {
        let listener = listener();
        let port = listener.local_addr().unwrap().port();
        let hangs = matches!(plan.answer.fate, Fate::Hang(_));
        let timeout = if hangs { HANG_TIMEOUT } else { PATIENCE };
        let (finish, finished) = mpsc::channel();
        std::thread::scope(|scope| {
            let handle = runtime.handle().clone();
            let app = scope.spawn(move || {
                let _runtime = handle.enter();
                app::serve(plan, &mut engine, &listener, &finished);
            });
            let sent = runtime.block_on(request::send(&plan.capture, port, timeout));
            drop(finish);
            app.join().unwrap();
            judge.answered(sent, ended(&judge))
        })
    };
    judge.report(outcome, (0, 0))
}
