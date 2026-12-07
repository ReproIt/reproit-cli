//! The proof that replay runs the path of a failure (decision 252). Replay
//! gives the app masked inputs, seeded state, and answered calls. So a
//! failure can replay as `fixed` with the bug still in the code: in trial 22
//! a masked name sent the app past its error log. A failure is `fixed` only
//! after a replay of the same capture gave `still_fails`. That replay writes
//! its proof to `.reproit/reproduced/<capture id>`. A kept check of a
//! failure needs none: `keep` stored it only when its replay still failed.

use std::path::PathBuf;

use reproit_engine::compare::Comparison;
use reproit_record::{Capture, Label, Verdict, encode_capture};
use sha2::{Digest as _, Sha256};

use crate::config::Project;
use crate::error::CliError;

/// Proofs kept for one capture, one for each set of `--set` values.
const PROOFS_PER_CAPTURE: usize = 32;

/// The capture as replay starts it: after `--set` and `--route`, before the
/// answers.
pub struct Replayed {
    digest: String,
    kept: bool,
}

impl Replayed {
    /// `kept` is true for a kept check that replays with no edit.
    pub fn new(capture: &Capture, kept: bool) -> Result<Replayed, CliError> {
        let bytes = encode_capture(capture).map_err(|e| CliError::capture(&capture.id, e))?;
        let digest = hex::encode(Sha256::digest(bytes));
        Ok(Replayed { digest, kept })
    }
}

/// The comparison that the command reports. A `still_fails` of a failure
/// writes its proof. A `fixed` with no proof becomes `incomplete`.
pub fn proven(
    project: &Project,
    capture: &Capture,
    replayed: &Replayed,
    comparison: Comparison,
) -> Result<Comparison, CliError> {
    if !claims_recorded_failure(capture) || replayed.kept {
        return Ok(comparison);
    }
    match comparison.verdict {
        Verdict::StillFails => {
            write(project, capture, &replayed.digest)?;
            Ok(comparison)
        }
        Verdict::Fixed => {
            let proofs = read(project, capture)?;
            let reproduced = proofs.contains(&replayed.digest);
            Ok(judged(capture, comparison, reproduced))
        }
        _ => Ok(comparison),
    }
}

/// A failure capture whose expected outcome is still the recorded failure.
/// A kept fixed check expects its new outcome, so its `fixed` is a compare.
fn claims_recorded_failure(capture: &Capture) -> bool {
    capture.label == Label::Failure && capture.expected.is_failure()
}

/// `comparison`, or `incomplete` when it is a `fixed` that no replay of the
/// failure supports. The failure kind does not matter: a status, a panic or
/// exception, an error log, and a crash all need the proof.
fn judged(capture: &Capture, comparison: Comparison, reproduced: bool) -> Comparison {
    if comparison.verdict != Verdict::Fixed || reproduced || !claims_recorded_failure(capture) {
        return comparison;
    }
    let id = &capture.id;
    let detail = format!(
        "{}\nreplay of this capture never gave still_fails, so this result proves no fix. \
         Replay the code that has the bug first: `reproit fix {id}` must give still_fails. \
         When it does not, replay takes another path than production: the app can read a \
         masked input (add a [redact] keep rule and capture the bug again), or the capture \
         misses state",
        comparison.detail
    );
    Comparison::new(Verdict::Incomplete, detail)
}

fn path(project: &Project, capture: &Capture) -> PathBuf {
    project
        .root
        .join(".reproit/reproduced")
        .join(capture.id.as_str())
}

fn read(project: &Project, capture: &Capture) -> Result<Vec<String>, CliError> {
    let path = path(project, capture);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(CliError::io(path.display(), &error)),
    }
}

/// Adds `digest` as the newest proof, and keeps the newest proofs only.
fn write(project: &Project, capture: &Capture, digest: &str) -> Result<(), CliError> {
    let mut proofs = read(project, capture)?;
    if proofs.iter().any(|proof| proof == digest) {
        return Ok(());
    }
    proofs.push(digest.to_owned());
    let start = proofs.len().saturating_sub(PROOFS_PER_CAPTURE);
    let path = path(project, capture);
    let io = |at: &PathBuf, error: std::io::Error| CliError::io(at.display(), &error);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| io(&dir.to_path_buf(), e))?;
    }
    let partial = path.with_extension("partial");
    let text = proofs[start..].join("\n") + "\n";
    std::fs::write(&partial, text).map_err(|e| io(&partial, e))?;
    std::fs::rename(&partial, &path).map_err(|e| io(&path, e))
}

#[cfg(test)]
mod tests {
    use reproit_record::{Body, Crash, CrashKind, CrashSource, ErrorIdentity, Outcome};
    use serde_json::json;

    use super::*;

    /// A failure capture of each kind, as the SDKs record it.
    fn failure(kind: &str) -> Capture {
        let outcome = json!({"status": 500, "headers": [], "body": {"encoding": "empty"},
            "body_digest": Body::Empty.digest(), "error": null});
        let operation = |id: &str, kind: &str| {
            json!({"id": id, "name": "POST /customers", "parent": null, "kind": kind,
                "input": {}, "effects": [], "outcome": outcome})
        };
        let mut capture: Capture = serde_json::from_value(json!({"format": 1, "id": "f-1",
            "label": "failure", "revision": "abcdef0", "runtime": "test", "sdk_version": "0",
            "request_id": null, "captured_at_ms": 0, "replayability": {"state": "complete"},
            "startup": operation("startup", "startup"), "prefix": [],
            "target": operation("h1", "task"), "expected": outcome, "children": [],
            "ported": null}))
        .unwrap();
        let identity = |error_type: &str| ErrorIdentity {
            error_type: error_type.into(),
            frame: "src/main.rs:18".into(),
            route: "POST /customers".into(),
            ..ErrorIdentity::default()
        };
        let (status, error) = match kind {
            "status" => (500, None),
            "crash" => (500, Some(identity("crashed:SIGSEGV"))),
            other => (200, Some(identity(other))),
        };
        if kind == "crash" {
            let kind = CrashKind::Signal {
                name: "SIGSEGV".into(),
            };
            let (memory_limit_bytes, peak_memory_bytes) = (None, None);
            let source = CrashSource::Crashed;
            capture.crash = Some(Crash {
                source,
                kind,
                memory_limit_bytes,
                peak_memory_bytes,
            });
        }
        capture.target.outcome = Outcome::new(status, vec![], Body::Empty, error);
        capture.expected = capture.target.outcome.clone();
        capture
    }

    fn verdict(capture: &Capture, verdict: Verdict, reproduced: bool) -> Verdict {
        judged(capture, Comparison::new(verdict, "status 200"), reproduced).verdict
    }

    /// Every kind: a `fixed` with no replay that still failed is
    /// `incomplete`, and with one it stays `fixed`. Other verdicts stay.
    #[test]
    fn a_fixed_failure_of_any_kind_needs_a_replay_that_still_failed() {
        for kind in ["status", "panic", "exception", "error_log", "crash"] {
            let capture = failure(kind);
            assert_eq!(
                verdict(&capture, Verdict::Fixed, false),
                Verdict::Incomplete,
                "{kind}"
            );
            assert_eq!(
                verdict(&capture, Verdict::Fixed, true),
                Verdict::Fixed,
                "{kind}"
            );
            for other in [
                Verdict::StillFails,
                Verdict::DifferentFailure,
                Verdict::Diverged,
            ] {
                assert_eq!(verdict(&capture, other, false), other, "{kind}");
            }
        }
        let detail = judged(
            &failure("error_log"),
            Comparison::new(Verdict::Fixed, "x"),
            false,
        );
        assert!(
            detail.detail.contains("never gave still_fails"),
            "{}",
            detail.detail
        );
    }

    /// A kept fixed check expects its new outcome: its `fixed` is a compare
    /// with that outcome and needs no proof. A success needs none either.
    #[test]
    fn a_kept_fixed_check_and_a_success_need_no_proof() {
        let mut kept = failure("error_log");
        kept.expected = Outcome::new(200, vec![], Body::Empty, None);
        assert_eq!(verdict(&kept, Verdict::Fixed, false), Verdict::Fixed);
        let mut success = failure("status");
        success.label = Label::Success;
        assert_eq!(verdict(&success, Verdict::Same, false), Verdict::Same);
    }
}
