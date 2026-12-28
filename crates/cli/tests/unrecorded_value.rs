//! The verdict of a replay whose app read a value that the capture does not hold.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use reproit_cli::judge::Judge;
use reproit_cli::replay::Verdict;
use reproit_engine::{Hider, QueueHub, Redactor, Replayer};
use reproit_record::{Kind, Outcome};

mod common;

fn verdict(kind: Kind, outcome: Outcome) -> anyhow::Result<Verdict> {
    let mut capture = common::failed_capture(1, None);
    capture.kind = kind;
    capture.effects.clear();
    capture.outcome = Outcome::new(if kind == Kind::Success { 200 } else { 500 }, None);
    let replayer = Replayer::new(capture.clone(), BTreeMap::new());
    let judge = Judge {
        capture,
        diff: false,
        ignore_fields: Vec::new(),
        routed: false,
        queue: QueueHub::new(replayer.clone()),
        replayer,
        queue_vars: Vec::new(),
        hider: Arc::new(Hider::new(&Redactor::new(&[], &[]), &BTreeSet::new())),
        proof: reproit_cli::proof::Proof::default(),
    };
    judge.report(Ok(Some(outcome)), (0, 0)).map(|report| report.result)
}

fn read_live(status: u16) -> Outcome {
    let unrecorded = Some("the value \"rate\" was not recorded".to_owned());
    Outcome { unrecorded, ..Outcome::new(status, None) }
}

#[test]
fn a_value_that_replay_read_live_never_gives_a_fix() {
    let err = verdict(Kind::Failure, read_live(200)).unwrap_err().to_string();
    assert!(err.ends_with("the value \"rate\" was not recorded"), "{err}");
    assert_eq!(verdict(Kind::Failure, Outcome::new(200, None)).unwrap(), Verdict::Fixed);
    assert_eq!(verdict(Kind::Failure, read_live(500)).unwrap(), Verdict::StillFails);
}

#[test]
fn a_success_check_is_still_judged_by_its_answer() {
    assert_eq!(verdict(Kind::Success, read_live(200)).unwrap(), Verdict::Pass);
    assert_eq!(verdict(Kind::Success, read_live(500)).unwrap(), Verdict::Regression);
}
