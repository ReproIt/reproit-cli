//! The baseline of a replay that ended prefix operations (decision 254). A
//! prefix operation can diverge with or without a fix, for example when a
//! masked input takes another branch. Its state can then decide the target,
//! so `fixed` alone proves nothing. A `still_fails` of the same replay, with
//! the same ended operations, shows that this replay reproduces the bug. So
//! `still_fails` saves the key of the replay, and a later `fixed` with that
//! key stands: only the code changed between the two.

use std::path::PathBuf;

use reproit_engine::compare::{Comparison, PREFIX_NOTE, ReplayEnd, compare};
use reproit_engine::serve::Divergence;
use reproit_record::encode::digest_json;
use reproit_record::{Capture, Verdict};
use serde_json::{Value, json};

use crate::config::Project;

/// Saves the baseline of a `still_fails`, and turns a `diverged` whose target
/// gave `fixed` into `fixed` when the same replay has a baseline.
pub fn apply(
    project: &Project,
    capture: &Capture,
    end: &ReplayEnd,
    seeded: bool,
    comparison: Comparison,
) -> Comparison {
    let ReplayEnd::AfterPrefixDivergence { prefix, end } = end else {
        return comparison;
    };
    // A capture always encodes: without the key no baseline is read or saved.
    let Some(path) = path(project, capture, prefix, seeded) else {
        return comparison;
    };
    match comparison.verdict {
        Verdict::StillFails => match save(&path) {
            Ok(()) => comparison,
            Err(error) => {
                let place = path.display();
                let note =
                    format!("the baseline for a later fix was not saved in {place}: {error}");
                Comparison::new(comparison.verdict, format!("{}\n{note}", comparison.detail))
            }
        },
        Verdict::Diverged if path.is_file() => {
            let target = compare(capture, end, &project.config.compare.ignore);
            if target.verdict != Verdict::Fixed {
                return comparison;
            }
            let reasons: Vec<&str> = prefix.iter().map(|d| d.reason.as_str()).collect();
            let detail = format!(
                "{}\n{PREFIX_NOTE}{}\nthe same replay gave still_fails before the change, so the \
                 change fixed it",
                target.detail,
                reasons.join("\n")
            );
            Comparison::new(Verdict::Fixed, detail)
        }
        _ => comparison,
    }
}

fn save(path: &PathBuf) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, b"")
}

/// The file of one replay: the capture as replayed (without the answers of
/// new target calls, which a fix can need), the replay kind, and the call
/// where each ended operation diverged.
fn path(
    project: &Project,
    capture: &Capture,
    prefix: &[Divergence],
    seeded: bool,
) -> Option<PathBuf> {
    let mut replayed = serde_json::to_value(capture).ok()?;
    if let Some(Value::Array(effects)) = replayed.pointer_mut("/target/effects") {
        effects.retain(|effect| effect["answered"] != json!(true));
    }
    let ended = prefix
        .iter()
        .map(|divergence| match &divergence.unrecorded {
            Some(call) => json!([call.operation, call.call.key()]),
            None => json!([divergence.reason]),
        });
    let ended: Vec<Value> = ended.collect();
    let key = digest_json(&json!({"capture": replayed, "seeded": seeded, "ended": ended}));
    let name = key.trim_start_matches("sha256:");
    Some(project.root.join(".reproit").join("baselines").join(name))
}

#[cfg(test)]
mod tests {
    use reproit_engine::serve::Divergence;
    use reproit_record::{Body, Call, OperationId, Outcome};
    use serde_json::json;

    use super::*;

    fn capture() -> Capture {
        let outcome = |status: u16| {
            json!({"status": status, "headers": [], "body": {"encoding": "empty"},
                "body_digest": Body::Empty.digest(), "error": null})
        };
        let operation = |id: &str, kind: &str| {
            let input = json!({"method": "GET", "path": "/x", "headers": [],
                "body": {"encoding": "empty"}});
            let input = if kind == "http" { input } else { json!({}) };
            json!({"id": id, "name": "GET /x", "parent": null, "kind": kind, "input": input,
                "effects": [], "outcome": outcome(500)})
        };
        serde_json::from_value(json!({"format": 1, "id": "f-1", "label": "failure",
            "revision": "abcdef0", "runtime": "test", "sdk_version": "0", "request_id": null,
            "captured_at_ms": 0, "replayability": {"state": "complete"},
            "startup": operation("startup", "startup"), "prefix": [operation("h0", "http")],
            "target": operation("h1", "http"), "expected": outcome(500), "children": [],
            "ported": null}))
        .unwrap()
    }

    fn ended(name: &str, status: u16) -> ReplayEnd {
        let operation = OperationId::try_from("h0".to_owned()).unwrap();
        let call = Call::Env { name: name.into() };
        let reason = format!("h0 (GET /x): env {name}");
        let outcome = Outcome::new(status, vec![], Body::Empty, None);
        let end = ReplayEnd::Outcome {
            outcome,
            handled: true,
            peak_memory_bytes: None,
        };
        let prefix = vec![Divergence::at(reason, &operation, &call, None)];
        ReplayEnd::AfterPrefixDivergence {
            prefix,
            end: Box::new(end),
        }
    }

    /// Decision 254: `fixed` after ended prefix operations stands only when
    /// the same replay gave `still_fails`, with the same ended calls and the
    /// same replay kind.
    #[test]
    fn a_fix_after_ended_prefix_operations_needs_the_same_replay_to_fail_first() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("reproit.toml");
        std::fs::write(&toml, "[app]\nstart = \"x\"\n").unwrap();
        let config = reproit_record::config::Config::load(&toml).unwrap();
        let root = dir.path().to_path_buf();
        let project = Project { root, config };
        let capture = capture();
        let verdict = |end: &ReplayEnd, seeded: bool| {
            let compared = compare(&capture, end, &[]);
            apply(&project, &capture, end, seeded, compared)
        };
        let fixed = ended("A", 200);
        assert_eq!(verdict(&fixed, false).verdict, Verdict::Diverged);
        let still = verdict(&ended("A", 500), false);
        assert_eq!(still.verdict, Verdict::StillFails, "{}", still.detail);
        let proven = verdict(&fixed, false);
        assert_eq!(proven.verdict, Verdict::Fixed, "{}", proven.detail);
        assert!(
            proven.detail.contains("h0 (GET /x): env A"),
            "{}",
            proven.detail
        );
        assert!(
            proven.detail.contains("gave still_fails before"),
            "{}",
            proven.detail
        );
        // Another ended call, or seeded replay, is another replay.
        assert_eq!(verdict(&ended("B", 200), false).verdict, Verdict::Diverged);
        assert_eq!(verdict(&fixed, true).verdict, Verdict::Diverged);
        // A different failure stays diverged also with a baseline.
        let failed = ended("A", 503);
        let compared = compare(&capture, &failed, &[]);
        let failed = apply(&project, &capture, &failed, false, compared);
        assert_eq!(failed.verdict, Verdict::Diverged, "{}", failed.detail);
    }
}
