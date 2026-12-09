//! The proof that replay runs the path of a failure (decisions 252, 254, and
//! 259). Masked inputs, seeded state, answers, and ended prefix operations can
//! each make the code with the bug replay as `fixed`. So each `still_fails`
//! writes a `proof` of its input and replay to `.reproit/proofs/<capture id>`.
//! A plain `fixed` needs a proof of the same input, and a `fixed` after ended
//! prefix operations a proof of the same input and replay.

use std::io::Read as _;
use std::path::PathBuf;

use reproit_engine::compare::{Comparison, ReplayEnd, recorded_failure};
use reproit_engine::serve::Divergence;
use reproit_record::encode::digest_json;
use reproit_record::{Capture, Expect, KeptProof, Label, Os, Verdict, encode_capture};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::commands::check::Decided;
use crate::config::Project;
use crate::error::CliError;

/// Proofs kept for one capture ID. The oldest goes first.
const PROOFS_PER_CAPTURE: usize = 32;
/// Far above 32 proofs. A larger file is not a record.
const RECORD_BYTES: u64 = 16 * 1024;

/// The capture as replay starts it (after `--set` and `--route`), without the
/// answers: a fix can need them, and the replay of the old code never asked
/// for them. An answer is always an added effect. Replay never reads
/// `expect`, so `keep --expect` finds the proof of `reproit <id>`.
fn input(capture: &Capture) -> Result<String, CliError> {
    let mut input = capture.clone();
    input.expect = Expect::Recorded;
    input.proof = None;
    for operation in input.operations_mut() {
        operation.effects.retain(|effect| !effect.is_answer());
    }
    let bytes = encode_capture(&input).map_err(|e| CliError::capture(&capture.id, e))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// The input, then strict or seeded and the call where each ended prefix
/// operation diverged: ended operations leave state that can decide the target.
fn proof(capture: &Capture, end: Option<&ReplayEnd>, seeded: bool) -> Result<String, CliError> {
    let prefix = match end {
        Some(ReplayEnd::AfterPrefixDivergence { prefix, .. }) => prefix.as_slice(),
        _ => &[],
    };
    let ended = |d: &Divergence| match &d.unrecorded {
        Some(call) => json!([call.operation, call.call.key()]),
        None => json!([d.reason]),
    };
    let ended: Vec<Value> = prefix.iter().map(ended).collect();
    let replay = digest_json(&json!({"seeded": seeded, "ended": ended}));
    let (input, replay) = (input(capture)?, replay.trim_start_matches("sha256:"));
    Ok(format!("{input} {replay}"))
}

/// One replay run (decision 280): a `fixed` after ended prefix operations
/// stands when the same replay gave `still_fails`, because only the code
/// changed. Else their state can decide it, so it is `diverged`. A kept fixed
/// or pinned check expects its outcome, so its `fixed` stands.
pub fn after_prefix(
    project: &Project,
    capture: &Capture,
    ran: &ReplayEnd,
    seeded: bool,
    comparison: Comparison,
) -> Result<Comparison, CliError> {
    let after = matches!(ran, ReplayEnd::AfterPrefixDivergence { .. });
    if !after || comparison.verdict != Verdict::Fixed || !recorded_failure(capture) {
        return Ok(comparison);
    }
    let before = &comparison.detail;
    if read(project, capture)?.contains(&proof(capture, Some(ran), seeded)?) {
        let same = "the same replay gave still_fails before the change, so the change fixed it";
        return Ok(Comparison::new(Verdict::Fixed, format!("{before}\n{same}")));
    }
    let detail = format!(
        "{before}\nthe target gave fixed, which that state can decide. Replay this capture on \
         the code before the fix: when it gives still_fails with the same ended operations, \
         the fix is proven"
    );
    Ok(Comparison::new(Verdict::Diverged, detail))
}

/// The deciding replay of a command. A `still_fails` writes its proof. A
/// `fixed` of a recorded failure with no proof of its input is `incomplete`.
/// `kept` is an unedited kept check: `keep` stored it only when it still
/// failed, so its plain `fixed` needs no proof. On another system, its proof
/// of a fix gives the real verdict (decision 343).
pub fn proven(
    project: &Project,
    capture: &Capture,
    kept: bool,
    (end, comparison, seeded): Decided,
) -> Result<Decided, CliError> {
    let comparison = match comparison.verdict {
        Verdict::StillFails => {
            write(project, capture, proof(capture, end.as_ref(), seeded)?)?;
            if let Some(marker) = other_system(project, capture) {
                let made = std::fs::create_dir_all(marker.with_file_name(""));
                let made = made.and_then(|()| std::fs::write(&marker, ""));
                made.map_err(|error| CliError::io(marker.display(), &error))?;
            }
            comparison
        }
        Verdict::Fixed | Verdict::Changed | Verdict::DifferentFailure
            if capture.label == Label::Failure
                && other_system(project, capture).is_some_and(|marker| !marker.is_file()) =>
        {
            let before = &comparison.detail;
            // The proof of an unedited kept check says that the bug was real and the fix
            // passed, so the verdict here guards the fix (decision 343).
            if let Some(proof) = capture.proof.filter(|_| kept) {
                let (reproduced, fixed) = (proof.reproduced, proof.fixed);
                let detail = format!(
                    "{before}\nthe kept check holds its proof: the failure reproduced on \
                     {reproduced} and the fix passed on {fixed}"
                );
                return Ok((end, Comparison::new(comparison.verdict, detail), seeded));
            }
            let (host, os) = (host_name(), capture.os.map_or("", Os::as_str));
            let detail = format!(
                "{before}\nthe failure did not reproduce on {host}. It was recorded on {os}: \
                 replay it there"
            );
            Comparison::new(Verdict::Unsupported, detail)
        }
        Verdict::Fixed if !kept => judged(capture, comparison, reproduced(project, capture)?),
        _ => comparison,
    };
    Ok((end, comparison, seeded))
}

/// `.reproit/reproduced/<system>/<id>` when this system is not the recorded one. A replay
/// on another system that ends without the failure can meet a bug of the recorded system,
/// so it proves no fix there until this system gave `still_fails` (decision 339).
fn other_system(project: &Project, capture: &Capture) -> Option<PathBuf> {
    capture.os.filter(|os| Os::HOST != Some(*os))?;
    let dir = project.root.join(".reproit/reproduced").join(host_name());
    Some(dir.join(capture.id.as_str()))
}

fn host_name() -> &'static str {
    Os::HOST.map_or(std::env::consts::OS, Os::as_str)
}

/// The system where the recorded failure of `capture` reproduced, for the proof that `keep`
/// stores: this one when a replay here gave `still_fails`, else the one that the unedited
/// kept check names. Call it before `keep` sets a new expected outcome, which is another input.
pub fn reproduced_on(
    project: &Project,
    capture: &Capture,
    kept: bool,
) -> Result<Option<Os>, CliError> {
    let marker = other_system(project, capture).is_some_and(|marker| marker.is_file());
    if Os::HOST.is_some() && (marker || reproduced(project, capture)?) {
        return Ok(Os::HOST);
    }
    Ok(capture.proof.filter(|_| kept).map(|proof| proof.reproduced))
}

/// The proof that a kept check stores (decision 343): only for a check that `keep` holds as
/// `fixed` after the failure reproduced. Any other check stores none.
pub fn of_fix(reproduced: Option<Os>, holds: Verdict) -> Option<KeptProof> {
    let fixed = Os::HOST.filter(|_| holds == Verdict::Fixed)?;
    reproduced.map(|reproduced| KeptProof { reproduced, fixed })
}

/// True when a replay of the input of `capture` gave `still_fails`.
pub fn reproduced(project: &Project, capture: &Capture) -> Result<bool, CliError> {
    let input = input(capture)?;
    let proofs = read(project, capture)?;
    Ok(proofs.iter().any(|p| p.starts_with(&input)))
}

/// `comparison`, or `incomplete` for a `fixed` that no replay of the failure
/// supports, for each failure kind. A kept fixed or pinned check expects its
/// new outcome, so its `fixed` is a compare.
fn judged(capture: &Capture, comparison: Comparison, reproduced: bool) -> Comparison {
    if comparison.verdict != Verdict::Fixed || reproduced || !recorded_failure(capture) {
        return comparison;
    }
    let (id, before) = (&capture.id, &comparison.detail);
    let detail = format!(
        "{before}\nreplay of this capture never gave still_fails, so this result proves no fix. \
         Replay the code that has the bug first: `reproit {id}` must give still_fails. \
         When it does not, replay takes another path than production: the app can read a \
         masked input (add a [redact] keep rule and capture the bug again), or the capture \
         misses state"
    );
    Comparison::new(Verdict::Incomplete, detail)
}

fn path(project: &Project, capture: &Capture) -> PathBuf {
    let dir = project.root.join(".reproit/proofs");
    dir.join(capture.id.as_str())
}

fn read(project: &Project, capture: &Capture) -> Result<Vec<String>, CliError> {
    let path = path(project, capture);
    let io = |error: std::io::Error| CliError::io(path.display(), &error);
    let file = match std::fs::File::open(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        file => file.map_err(io)?,
    };
    let mut text = String::new();
    let mut limited = file.take(RECORD_BYTES + 1);
    limited.read_to_string(&mut text).map_err(io)?;
    let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let both = |(a, b): (&str, &str)| digest(a) && digest(b);
    let pair = |l: &str| l.split_once(' ').is_some_and(both);
    if text.len() as u64 > RECORD_BYTES || !text.lines().all(pair) {
        let reason = "is not a proof record. Remove it and replay the bug again";
        return Err(CliError::Replay(format!("{} {reason}", path.display())));
    }
    Ok(text.lines().map(str::to_owned).collect())
}

/// Adds `proof` as the newest, keeps the newest only, and replaces the file atomically.
fn write(project: &Project, capture: &Capture, proof: String) -> Result<(), CliError> {
    let mut proofs = read(project, capture)?;
    if proofs.contains(&proof) {
        return Ok(());
    }
    proofs.push(proof);
    let start = proofs.len().saturating_sub(PROOFS_PER_CAPTURE);
    let path = path(project, capture);
    let io = |at: &PathBuf, error: std::io::Error| CliError::io(at.display(), &error);
    let dir = project.root.join(".reproit/proofs");
    std::fs::create_dir_all(&dir).map_err(|e| io(&dir, e))?;
    let partial = path.with_file_name(format!("{}.partial", capture.id.as_str()));
    let text = proofs[start..].join("\n") + "\n";
    std::fs::write(&partial, text).map_err(|e| io(&partial, e))?;
    std::fs::rename(&partial, &path).map_err(|e| io(&path, e))
}

#[cfg(test)]
mod tests {
    use reproit_engine::compare::compare;
    use reproit_record::{
        Body, Call, Crash, CrashKind, CrashSource, Effect, ErrorIdentity, OperationId, Outcome,
    };
    use serde_json::json;

    use super::*;

    fn outcome(status: u16) -> Value {
        json!({"status": status, "headers": [], "body": {"encoding": "empty"},
            "body_digest": Body::Empty.digest(), "error": null})
    }

    /// A 500 failure whose target follows one prefix request.
    fn capture() -> Capture {
        let operation = |id: &str, kind: &str| {
            let input = json!({"method": "GET", "path": "/x", "headers": [],
                "body": {"encoding": "empty"}});
            let input = if kind == "http" { input } else { json!({}) };
            json!({"id": id, "name": "GET /x", "parent": null, "kind": kind, "input": input,
                "effects": [], "outcome": outcome(500)})
        };
        serde_json::from_value(json!({"format": 2, "id": "f-1", "label": "failure",
            "revision": "abcdef0", "runtime": "test", "sdk_version": "0", "request_id": null,
            "captured_at_ms": 0, "replayability": {"state": "complete"},
            "startup": operation("startup", "startup"), "prefix": [operation("h0", "http")],
            "target": operation("h1", "http"), "expected": outcome(500), "children": [],
            "ported": null}))
        .unwrap()
    }

    /// A failure capture of each kind, as the SDKs record it.
    fn failure(kind: &str) -> Capture {
        let mut capture = capture();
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

    fn project() -> (tempfile::TempDir, Project) {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("reproit.toml");
        std::fs::write(&toml, "[app]\nstart = \"x\"\n").unwrap();
        let config = reproit_record::config::Config::load(&toml).unwrap();
        let root = dir.path().to_path_buf();
        (dir, Project { root, config })
    }

    fn replied(status: u16) -> ReplayEnd {
        let outcome = Outcome::new(status, vec![], Body::Empty, None);
        ReplayEnd::Outcome {
            outcome,
            handled: true,
            peak_memory_bytes: None,
        }
    }

    /// The target replied with `status` after `h0` ended at env `name`.
    fn ended(name: &str, status: u16) -> ReplayEnd {
        let operation = OperationId::try_from("h0".to_owned()).unwrap();
        let call = Call::Env { name: name.into() };
        let reason = format!("h0 (GET /x): env {name}");
        let prefix = vec![Divergence::at(reason, &operation, &call, None)];
        ReplayEnd::AfterPrefixDivergence {
            prefix,
            end: Box::new(replied(status)),
        }
    }

    /// One command: each run, then the proof of the deciding replay.
    fn decided(
        project: &Project,
        capture: &Capture,
        kept: bool,
        end: &ReplayEnd,
        seeded: bool,
    ) -> Comparison {
        let compared = compare(capture, end, &[]);
        let run = after_prefix(project, capture, end, seeded, compared).unwrap();
        let decided = (Some(end.clone()), run, seeded);
        proven(project, capture, kept, decided).unwrap().1
    }

    fn verdict(capture: &Capture, verdict: Verdict, reproduced: bool) -> Verdict {
        judged(capture, Comparison::new(verdict, "status 200"), reproduced).verdict
    }

    /// Decision 252: every kind gives `incomplete` for a `fixed` with no
    /// replay that still failed, and `fixed` with one. Other verdicts stay.
    #[test]
    fn a_fixed_failure_of_any_kind_needs_a_replay_that_still_failed() {
        for kind in ["status", "panic", "exception", "error_log", "crash"] {
            let capture = failure(kind);
            let fixed = verdict(&capture, Verdict::Fixed, false);
            assert_eq!(fixed, Verdict::Incomplete, "{kind}");
            let fixed = verdict(&capture, Verdict::Fixed, true);
            assert_eq!(fixed, Verdict::Fixed, "{kind}");
            for other in [
                Verdict::StillFails,
                Verdict::DifferentFailure,
                Verdict::Diverged,
            ] {
                assert_eq!(verdict(&capture, other, false), other, "{kind}");
            }
        }
        let fixed = Comparison::new(Verdict::Fixed, "x");
        let detail = judged(&failure("error_log"), fixed, false).detail;
        assert!(detail.contains("never gave still_fails"), "{detail}");
    }

    /// A kept fixed or pinned check expects its new outcome: its `fixed` is
    /// a compare with that outcome and needs no proof. A success needs none
    /// either.
    #[test]
    fn a_kept_fixed_check_and_a_success_need_no_proof() {
        let mut kept = failure("error_log");
        kept.expect = reproit_record::Expect::Kept;
        kept.expected = Outcome::new(200, vec![], Body::Empty, None);
        assert_eq!(verdict(&kept, Verdict::Fixed, false), Verdict::Fixed);
        kept.expected = Outcome::new(503, vec![], Body::Empty, None);
        assert_eq!(verdict(&kept, Verdict::Fixed, false), Verdict::Fixed);
        let mut success = failure("status");
        success.label = Label::Success;
        assert_eq!(verdict(&success, Verdict::Same, false), Verdict::Same);
    }

    /// Decision 252 through the record: a plain `fixed` is `incomplete`
    /// until a replay of the same input gave `still_fails`, also when that
    /// replay ended prefix operations. Answers are not part of the input.
    /// An unedited kept check needs no proof.
    #[test]
    fn a_plain_fix_needs_a_still_fails_of_the_same_input() {
        let (_dir, project) = project();
        let capture = capture();
        let fix = decided(&project, &capture, false, &replied(200), false);
        assert_eq!(fix.verdict, Verdict::Incomplete, "{}", fix.detail);
        assert!(!reproduced(&project, &capture).unwrap());
        assert_eq!(
            decided(&project, &capture, true, &replied(200), false).verdict,
            Verdict::Fixed
        );
        let still = decided(&project, &capture, false, &ended("A", 500), true);
        assert_eq!(still.verdict, Verdict::StillFails, "{}", still.detail);
        assert!(reproduced(&project, &capture).unwrap());
        let mut answered = capture.clone();
        let mut effect = Effect::new(0, Call::Env { name: "NEW".into() }, json!({"value": "x"}));
        effect = effect.into_answer();
        answered.target.effects.push(effect);
        let fix = decided(&project, &answered, false, &replied(200), false);
        assert_eq!(fix.verdict, Verdict::Fixed, "{}", fix.detail);
        // An edit by `--set` is another input.
        let mut edited = capture.clone();
        edited.captured_at_ms = 1;
        let fix = decided(&project, &edited, false, &replied(200), false);
        assert_eq!(fix.verdict, Verdict::Incomplete, "{}", fix.detail);
    }

    /// Decision 254: `fixed` after ended prefix operations stands only when
    /// the same replay gave `still_fails`, with the same ended calls and the
    /// same replay kind. Unedited kept checks follow the same rule.
    #[test]
    fn a_fix_after_ended_prefix_operations_needs_the_same_replay_to_fail_first() {
        let (_dir, project) = project();
        let capture = capture();
        for kept in [false, true] {
            let fixed = ended("A", 200);
            let verdict =
                |end: &ReplayEnd, seeded| decided(&project, &capture, kept, end, seeded).verdict;
            let still_failed = path(&project, &capture).is_file();
            let before = if still_failed {
                Verdict::Fixed
            } else {
                Verdict::Diverged
            };
            assert_eq!(verdict(&fixed, false), before);
            assert_eq!(verdict(&ended("A", 500), false), Verdict::StillFails);
            let proven = decided(&project, &capture, kept, &fixed, false);
            assert_eq!(proven.verdict, Verdict::Fixed, "{}", proven.detail);
            assert!(
                proven.detail.contains("h0 (GET /x): env A"),
                "{}",
                proven.detail
            );
            let gave = "the same replay gave still_fails before the change";
            assert!(proven.detail.contains(gave), "{}", proven.detail);
            // Another ended call, or seeded replay, is another replay.
            assert_eq!(verdict(&ended("B", 200), false), Verdict::Diverged);
            assert_eq!(verdict(&fixed, true), Verdict::Diverged);
            // A different failure stays diverged also with a proof.
            assert_eq!(verdict(&ended("A", 503), false), Verdict::Diverged);
        }
    }

    /// Decision 339: on a system other than the recorded one, a failure that
    /// does not reproduce is `unsupported`, never `fixed`, until a replay on
    /// this system gave `still_fails` and wrote its marker. A capture of an
    /// unknown system or of this system keeps today's verdicts.
    #[test]
    fn a_bug_of_another_system_proves_no_fix_until_it_reproduced_here() {
        let fresh = project;
        let (_dir, project) = fresh();
        let mut capture = capture();
        let other = [Os::Linux, Os::Macos, Os::Windows]
            .into_iter()
            .find(|os| Some(*os) != Os::HOST);
        capture.os = other;
        let (host, os) = (host_name(), other.unwrap());
        for (kept, end) in [
            (false, replied(200)),
            (true, replied(200)),
            (false, replied(503)),
        ] {
            let ran = decided(&project, &capture, kept, &end, false);
            assert_eq!(ran.verdict, Verdict::Unsupported, "{}", ran.detail);
            let why = format!("did not reproduce on {host}. It was recorded on {os}: replay it");
            assert!(ran.detail.contains(&why), "{}", ran.detail);
        }
        let marker = project
            .root
            .join(".reproit/reproduced")
            .join(host)
            .join("f-1");
        assert!(!marker.exists());
        let still = decided(&project, &capture, false, &replied(500), false);
        assert_eq!(still.verdict, Verdict::StillFails);
        assert!(marker.is_file(), "{}", marker.display());
        let fix = decided(&project, &capture, false, &replied(200), false);
        assert_eq!(fix.verdict, Verdict::Fixed, "{}", fix.detail);
        // An unknown system and this system keep the proof rule of decision 252.
        for os in [None, Os::HOST] {
            let (_dir, project) = fresh();
            capture.os = os;
            let fix = decided(&project, &capture, false, &replied(200), false);
            assert_eq!(fix.verdict, Verdict::Incomplete, "{os:?}: {}", fix.detail);
            decided(&project, &capture, false, &replied(500), false);
            assert!(!project.root.join(".reproit/reproduced").exists());
        }
        // A success of another system compares as usual.
        let (_dir, project) = fresh();
        (capture.os, capture.label) = (other, Label::Success);
        let changed = decided(&project, &capture, false, &replied(200), false);
        assert_eq!(changed.verdict, Verdict::Changed, "{}", changed.detail);
    }

    fn other_than_host() -> Os {
        let mut others = [Os::Linux, Os::Macos, Os::Windows].into_iter();
        others.find(|os| Some(*os) != Os::HOST).unwrap()
    }

    /// `keep` of `end` as `keep_one` runs it: the proof step, the system that reproduced the
    /// failure, the held outcome, then the proof of the fix. The JSON round trip is the
    /// committed file.
    fn keep(project: &Project, capture: &Capture, kept: bool, end: ReplayEnd) -> Capture {
        let comparison = decided(project, capture, kept, &end, false);
        let reproduced = reproduced_on(project, capture, kept).unwrap();
        let mut stored = capture.clone();
        let decided = (Some(end), comparison, false);
        let verb = ("kept", "reproit keep f-1");
        let stated = Expect::Recorded;
        let holds = crate::commands::keep::expect(project, &mut stored, &decided, verb, stated);
        stored.proof = of_fix(reproduced, holds.unwrap());
        reproit_record::decode_capture(&encode_capture(&stored).unwrap()).unwrap()
    }

    /// Decision 343: `keep` stores where the failure reproduced and where the fix passed. On
    /// another system, `check` of that kept check gives the real verdict, not `unsupported`.
    /// Without the proof, or once edited, it is `unsupported` with the reason (decision 339).
    #[test]
    fn a_kept_check_with_its_proof_gives_the_real_verdict_on_another_system() {
        let (host, other) = (Os::HOST.unwrap(), other_than_host());
        let fresh = project;
        let (_dir, project) = fresh();
        let mut capture = capture();
        capture.os = Some(host);
        let still = decided(&project, &capture, false, &replied(500), false);
        assert_eq!(still.verdict, Verdict::StillFails, "{}", still.detail);
        let mut kept = keep(&project, &capture, false, replied(200));
        let proof = KeptProof {
            reproduced: host,
            fixed: host,
        };
        assert_eq!(kept.proof, Some(proof));
        // The same check, recorded and kept on the other system, then checked on a clone here.
        kept.os = Some(other);
        kept.proof = Some(KeptProof {
            reproduced: other,
            fixed: other,
        });
        let (_ci, ci) = fresh();
        let fix = decided(&ci, &kept, true, &replied(200), false);
        assert_eq!(fix.verdict, Verdict::Fixed, "{}", fix.detail);
        let why = format!("the failure reproduced on {other} and the fix passed on {other}");
        assert!(fix.detail.contains(&why), "{}", fix.detail);
        for status in [200, 503, 500] {
            let ran = decided(&ci, &kept, true, &replied(status), false);
            let real = compare(&kept, &replied(status), &[]).verdict;
            assert_eq!(ran.verdict, real, "{status}: {}", ran.detail);
            assert_ne!(
                ran.verdict,
                Verdict::Unsupported,
                "{status}: {}",
                ran.detail
            );
        }
        let mut unproven = kept.clone();
        unproven.proof = None;
        for (check, unedited) in [(&unproven, true), (&kept, false)] {
            let (_ci, ci) = fresh();
            let ran = decided(&ci, check, unedited, &replied(200), false);
            assert_eq!(ran.verdict, Verdict::Unsupported, "{}", ran.detail);
            let why = format!("did not reproduce on {host}. It was recorded on {other}");
            assert!(ran.detail.contains(&why), "{}", ran.detail);
        }
    }

    /// Decision 343: `keep` stores a proof only for a fix after it saw the failure reproduce.
    /// A re-keep with no reproduction here keeps the reproduction of the check it replaces.
    #[test]
    fn keep_stores_a_proof_only_for_a_fix_after_the_failure_reproduced() {
        let (host, other) = (Os::HOST.unwrap(), other_than_host());
        let fresh = project;
        let (_dir, project) = fresh();
        let mut capture = capture();
        capture.os = Some(host);
        // A plain fix with no replay that still failed is `incomplete`, so `keep` refuses it.
        let fix = decided(&project, &capture, false, &replied(200), false);
        assert_eq!(fix.verdict, Verdict::Incomplete, "{}", fix.detail);
        assert_eq!(reproduced_on(&project, &capture, false).unwrap(), None);
        // An unedited kept check passes with no record of a reproduction, and gets no proof.
        assert_eq!(keep(&project, &capture, true, replied(200)).proof, None);
        // A check that still fails proves no fix.
        assert_eq!(keep(&project, &capture, false, replied(500)).proof, None);
        assert_eq!(
            reproduced_on(&project, &capture, false).unwrap(),
            Some(host)
        );
        // The proof is not part of the input, so the record still matches.
        let mut proven = capture.clone();
        let proof = KeptProof {
            reproduced: other,
            fixed: other,
        };
        proven.proof = Some(proof);
        assert!(reproduced(&project, &proven).unwrap());
        assert_eq!(
            keep(&project, &proven, true, replied(200))
                .proof
                .unwrap()
                .reproduced,
            host
        );
        // With no reproduction here, only an unedited kept check carries its own.
        let (_clone, clone) = fresh();
        let carried = keep(&clone, &proven, true, replied(200)).proof;
        let fixed = host;
        assert_eq!(carried, Some(KeptProof { fixed, ..proof }));
        assert_eq!(reproduced_on(&clone, &proven, false).unwrap(), None);
    }

    /// The record keeps the newest 32 proofs, and refuses a file that is
    /// not a record.
    #[test]
    fn the_record_is_bounded_and_checked() {
        let (_dir, project) = project();
        let capture = capture();
        let proofs = (0..=PROOFS_PER_CAPTURE).map(|n| format!("{n:064x} {}", "0".repeat(64)));
        let proofs: Vec<String> = proofs.collect();
        for proof in &proofs {
            write(&project, &capture, proof.clone()).unwrap();
        }
        let read = read(&project, &capture).unwrap();
        assert_eq!(read, proofs[1..]);
        std::fs::write(path(&project, &capture), "not a proof\n").unwrap();
        let error = super::read(&project, &capture).unwrap_err().to_string();
        assert!(error.contains("not a proof record"), "{error}");
    }
}
