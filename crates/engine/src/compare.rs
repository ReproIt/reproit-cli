//! The verdict of one replay. A failure gives `fixed`, `still_fails`, or
//! `different_failure`. A success gives `same` or `changed`. A failure kept
//! after its fix expects its new outcome (a success, or a pinned failure), so
//! a later wrong outcome is `changed` or `different_failure`.

use reproit_record::config::IgnoreRule;
use reproit_record::effect::is_secret_header;
use reproit_record::{
    Body, Capture, Crash, CrashKind, Expect, Label, Outcome, Replayability, Verdict,
};
use serde::Serialize;
use serde_json::Value;
use std::cell::Cell;
use std::collections::BTreeSet;

use crate::redact::Redactor;
use crate::redact::json_text::masked_text_matches;
use crate::redact::mask_match::{MaskRead, read_mask};
use crate::serve::{Divergence, Unrecorded};

/// Headers that depend on the connection, the server clock, or only on the
/// body, which is compared anyway. A framework can add `content-length` outside
/// the recording layer, and Express computes `etag` over the unredacted body.
pub(crate) const TRANSPORT_HEADERS: &[&str] = &[
    "date",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "content-length",
    "etag",
];

#[derive(Clone, Debug)]
pub enum ReplayEnd {
    /// `handled` is false when no route or job handler took the input.
    Outcome {
        outcome: Outcome,
        handled: bool,
        peak_memory_bytes: Option<u64>,
    },
    /// The app process ended during the target, as `kind`.
    Exited { kind: CrashKind, detail: String },
    /// Replay of a crash target reached the point where its recording ends:
    /// the crash of production (decision 279).
    AtCrash(String),
    /// A call had no recording.
    Diverged(Divergence),
    /// A call past the cut of an operation at the effect limit (decision 306).
    PastCut(String),
    /// The app stopped or timed out before it gave an outcome.
    Crashed(String),
    /// Prefix operations diverged and were ended, and replay went on. `prefix`
    /// holds the first divergence of each, in order. `end` is what the target
    /// then did.
    AfterPrefixDivergence {
        prefix: Vec<Divergence>,
        end: Box<ReplayEnd>,
    },
}

impl ReplayEnd {
    /// The first call with no recording: where replay stopped. A prefix
    /// operation ran before the target, so its call comes first.
    pub fn unrecorded(&self) -> Option<&Unrecorded> {
        match self {
            ReplayEnd::Diverged(divergence) => divergence.unrecorded.as_ref(),
            ReplayEnd::AfterPrefixDivergence { prefix, end } => {
                let mut prefix = prefix.iter().filter_map(|d| d.unrecorded.as_ref());
                prefix.next().or_else(|| end.unrecorded())
            }
            _ => None,
        }
    }

    /// The call that decided a `diverged`: the target's own call, else the
    /// call where the first ended prefix operation diverged (decision 264).
    pub fn deciding(&self) -> Option<&Unrecorded> {
        self.target().unrecorded().or_else(|| self.unrecorded())
    }

    /// What the target did, also after ended prefix operations.
    pub fn target(&self) -> &ReplayEnd {
        match self {
            ReplayEnd::AfterPrefixDivergence { end, .. } => end.target(),
            end => end,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Comparison {
    pub verdict: Verdict,
    pub detail: String,
}

impl Comparison {
    pub fn new(verdict: Verdict, detail: impl Into<String>) -> Comparison {
        let detail = detail.into();
        Comparison { verdict, detail }
    }
}

/// The verdict for one replay of `capture`.
pub fn compare(capture: &Capture, end: &ReplayEnd, ignore: &[IgnoreRule]) -> Comparison {
    if let Replayability::Incomplete { reason, cut } = &capture.replayability
        && cut.is_empty()
    {
        return Comparison::new(Verdict::Incomplete, reason);
    }
    if let Replayability::Unsupported { reason } = &capture.replayability {
        return Comparison::new(Verdict::Unsupported, reason);
    }
    let (actual, handled) = match end {
        ReplayEnd::AfterPrefixDivergence { prefix, end } => {
            let reasons: Vec<&str> = prefix.iter().map(|d| d.reason.as_str()).collect();
            let comparison = compare(capture, end, ignore);
            return after_prefix_divergence(comparison, &reasons.join("\n"));
        }
        ReplayEnd::Diverged(divergence) => {
            return Comparison::new(Verdict::Diverged, &divergence.reason);
        }
        ReplayEnd::PastCut(detail) => return Comparison::new(Verdict::Incomplete, detail),
        ReplayEnd::Exited { kind, detail } if capture.crash.is_some() => {
            return crash_verdict(capture.crash.as_ref(), kind, detail);
        }
        ReplayEnd::AtCrash(detail) if capture.crash.is_some() || capture.cancelled() => {
            let point = if capture.crash.is_some() {
                "crash"
            } else {
                "cancel"
            };
            let detail = format!("replay reached the {point}: {detail}");
            return Comparison::new(Verdict::StillFails, detail);
        }
        ReplayEnd::Crashed(reason)
        | ReplayEnd::Exited { detail: reason, .. }
        | ReplayEnd::AtCrash(reason) => {
            let verdict = match capture.label {
                Label::Failure => Verdict::DifferentFailure,
                Label::Success => Verdict::Changed,
            };
            return Comparison::new(verdict, format!("app ended without an outcome: {reason}"));
        }
        ReplayEnd::Outcome {
            outcome,
            handled,
            peak_memory_bytes,
        } => match out_of_memory(capture.crash.as_ref(), *peak_memory_bytes) {
            Some(detail) => return Comparison::new(Verdict::StillFails, detail),
            None => (outcome, *handled),
        },
    };
    if let Some(reason) = stale_reason(capture, actual, handled) {
        return Comparison::new(Verdict::Stale, reason);
    }
    match (capture.label, capture.expect) {
        (Label::Failure, _) | (_, Expect::Status { .. }) => {
            compare_failure(capture, actual, ignore)
        }
        (Label::Success, _) => match compared(&capture.expected, actual, ignore, masker(capture)) {
            Ok(unread) => Comparison::new(Verdict::Same, same_detail("the same", unread)),
            Err(difference) => Comparison::new(Verdict::Changed, difference),
        },
    }
}

/// A prefix operation that diverged leaves state that can differ from the
/// recording. Only `still_fails`, `same`, and `fixed` can stand. Any other
/// verdict becomes `diverged`. The proof step reads a `fixed` (decision 280).
fn after_prefix_divergence(comparison: Comparison, reason: &str) -> Comparison {
    let note = format!("{PREFIX_NOTE}{reason}");
    match comparison.verdict {
        Verdict::StillFails | Verdict::Same | Verdict::Fixed => {
            Comparison::new(comparison.verdict, format!("{}\n{note}", comparison.detail))
        }
        Verdict::Diverged | Verdict::Stale | Verdict::Incomplete | Verdict::Unsupported => {
            comparison
        }
        other => {
            let gave = other.as_str();
            let detail = format!("{note}\nthe target gave {gave}, which that state can decide");
            Comparison::new(Verdict::Diverged, detail)
        }
    }
}

/// How a verdict detail names the prefix operations that replay ended.
pub const PREFIX_NOTE: &str = "a prefix operation diverged and was ended: ";

/// A crash still fails when the replayed app ends the same way. A crash
/// seen only at the next start (`unknown`) still fails on any crash.
fn crash_verdict(crash: Option<&Crash>, kind: &CrashKind, detail: &str) -> Comparison {
    // Replay has no memory limit, but a host that runs out kills the app.
    let killed = matches!(kind, CrashKind::Signal { name } if name == "SIGKILL");
    let same = match crash.map(|crash| &crash.kind) {
        Some(CrashKind::Unknown) => true,
        Some(CrashKind::OutOfMemory) => killed,
        other => other == Some(kind),
    };
    let verdict = if same {
        Verdict::StillFails
    } else {
        Verdict::DifferentFailure
    };
    Comparison::new(verdict, format!("the app ended with {kind}: {detail}"))
}

/// Replay has no cgroup, so an out-of-memory crash still fails when the
/// peak memory of the replayed app reaches the recorded limit.
fn out_of_memory(crash: Option<&Crash>, peak: Option<u64>) -> Option<String> {
    let kind = |c: &&Crash| matches!(c.kind, CrashKind::OutOfMemory | CrashKind::Unknown);
    let limit = crash.filter(kind)?.memory_limit_bytes?;
    let peak = peak.filter(|peak| *peak >= limit)?;
    let detail = format!("peak memory {peak} bytes reached the recorded limit of {limit} bytes");
    Some(detail)
}

/// A stated outcome decides first: replay that gives it passes, with its
/// error log, as `same` when it is the recorded outcome and else as `fixed`
/// (decision 305). Then the recorded failure gives `still_fails`, also for a
/// new status with the same error log (decision 281).
fn compare_failure(capture: &Capture, actual: &Outcome, ignore: &[IgnoreRule]) -> Comparison {
    let status = format!("status {}", actual.status);
    let detail = match &actual.error {
        Some(e) => format!("{status}: {}", e.describe()),
        None => status,
    };
    let expected = &capture.expected;
    // Why replay gives the stated outcome, or what differs from a kept success.
    let met = match capture.expect {
        Expect::Status { status } => Ok((actual.status == status).then(|| detail.clone())),
        Expect::Kept if expected.is_failure() => Ok(
            same_status_failure(expected, actual).then(|| format!("expected failure: {detail}"))
        ),
        // A kept success holds no failure: a failure never meets it.
        Expect::Kept if actual.is_failure() => Ok(None),
        Expect::Kept => compared(expected, actual, ignore, masker(capture))
            .map(|unread| Some(same_detail("the kept fixed outcome", unread))),
        Expect::Recorded => Ok(None),
    };
    if let Ok(Some(why)) = met {
        let same = same_status_failure(&capture.target.outcome, actual);
        return Comparison::new(if same { Verdict::Same } else { Verdict::Fixed }, why);
    }
    if same_failure(&capture.target.outcome, actual) {
        return Comparison::new(Verdict::StillFails, detail);
    }
    let verdict = match (capture.expect, met) {
        _ if actual.is_failure() => Verdict::DifferentFailure,
        (Expect::Recorded, _) => Verdict::Fixed,
        (_, Err(difference)) => return Comparison::new(Verdict::Changed, difference),
        _ => Verdict::Changed,
    };
    Comparison::new(verdict, detail)
}

fn same_status_failure(before: &Outcome, after: &Outcome) -> bool {
    before.status == after.status && same_failure(before, after)
}

/// The check passes on anything but its recorded failure, so a `fixed` needs a
/// replay that gave `still_fails` first (decision 259).
pub fn recorded_failure(capture: &Capture) -> bool {
    match capture.expect {
        Expect::Recorded => capture.label == Label::Failure,
        Expect::Status { .. } => true,
        Expect::Kept => false,
    }
}

/// What the user stated that replay must give, as verdicts name it:
/// `status 200`, or `failure: status 503` for a pinned failure.
pub fn stated(capture: &Capture) -> Option<String> {
    match capture.expect {
        Expect::Status { status } => Some(format!("status {status}")),
        Expect::Kept if capture.expected.is_failure() => {
            Some(format!("failure: {}", failure_text(&capture.expected)))
        }
        _ => None,
    }
}

/// The same bug: the same error identity, or with none, the same status.
fn same_failure(before: &Outcome, after: &Outcome) -> bool {
    match (&before.error, &after.error) {
        (Some(before), Some(after)) => before.same_identity(after),
        (None, None) => before.status == after.status,
        _ => false,
    }
}

/// A pinned failure as verdicts name it: `status 503`, and an error type
/// that the status does not name already.
pub fn failure_text(outcome: &Outcome) -> String {
    let status = format!("status {}", outcome.status);
    match &outcome.error {
        Some(e) if e.error_type != format!("http_{}", outcome.status) => {
            format!("{status}: {}", e.error_type)
        }
        _ => status,
    }
}

/// The input is rejected now: no handler takes it, or a success capture's
/// request no longer validates. A 404 from a handler is an ordinary outcome,
/// because a fix can return it.
fn stale_reason(capture: &Capture, actual: &Outcome, handled: bool) -> Option<String> {
    let recorded = capture.target.outcome.status;
    (actual.status != recorded).then_some(())?;
    let route_gone = !handled && matches!(actual.status, 404 | 405);
    let rejected =
        matches!(actual.status, 400 | 422) && capture.label == Label::Success && recorded < 400;
    let why = format!(
        "input rejected with status {} (recorded {recorded}): port it with \
         `reproit keep {} --route` or `--set`",
        actual.status, capture.id
    );
    (route_gone || rejected).then_some(why)
}

/// The redactor that makes the masks of `capture` again: the deployment
/// key of replay, when the capture names the same key.
pub fn masker(capture: &Capture) -> Option<&'static Redactor> {
    let redactor = crate::buffer::rules_redactor();
    let key = capture.mask_key.as_deref();
    (key.is_some() && key == redactor.key_id()).then_some(redactor)
}

/// The detail of an outcome that is the same, or the same as the kept one.
fn same_detail(same: &str, unread: bool) -> String {
    let note = unread.then_some(", but a masked value could not be compared");
    format!("outcome is {same}{}", note.unwrap_or_default())
}

/// The first difference between two outcomes after the ignore rules, or
/// `Ok(true)` when a recorded mask could not be read. With `masker` a recorded
/// mask is compared with the mask of the replayed value. Without it,
/// `read_mask` decides (decision 244).
pub(crate) fn compared(
    expected: &Outcome,
    actual: &Outcome,
    ignore: &[IgnoreRule],
    masker: Option<&Redactor>,
) -> Result<bool, String> {
    let unread = Cell::new(false);
    let same_value = |mask: &Value, now: &Value| match read_mask(mask, now, masker) {
        MaskRead::Same => true,
        MaskRead::Unread => {
            unread.set(true);
            true
        }
        MaskRead::Differs => false,
    };
    // JSON text in a string can hold masks too (decision 180).
    let same_text = |before: &str, after: &str| {
        let text = |value: &str| Value::String(value.to_owned());
        same_value(&text(before), &text(after)) || masked_text_matches(before, after, &same_value)
    };
    let (before, after) = (expected.status, actual.status);
    if before != after {
        return Err(format!("status {before} became {after}"));
    }
    let compared = |name: &String| {
        let ignored = ignore.contains(&IgnoreRule::Header(name.clone()));
        !is_secret_header(name) && !TRANSPORT_HEADERS.contains(&name.as_str()) && !ignored
    };
    let headers = |outcome: &Outcome| -> Vec<(String, String)> {
        let pairs = outcome.headers.iter().filter(|(name, _)| compared(name));
        pairs.cloned().collect()
    };
    let (before, after) = (headers(expected), headers(actual));
    let same = |(b, a): (&(String, String), &(String, String))| {
        b.0 == a.0 && (b.1 == a.1 || same_text(&b.1, &a.1))
    };
    let pairs = |at: usize| before.get(at).zip(after.get(at));
    if let Some(at) = (0..before.len().max(after.len())).find(|at| !pairs(*at).is_some_and(same)) {
        let changed = before.get(at).or(after.get(at));
        let name = changed.map_or("", |(name, _)| name.as_str());
        return Err(format!("header {name} changed"));
    }
    match (&expected.body, &actual.body) {
        (Body::Json { value: before }, Body::Json { value: after }) => {
            let (mut before, mut after) = (before.clone(), after.clone());
            for rule in ignore {
                if let IgnoreRule::Body(path) = rule {
                    path.remove(&mut before);
                    path.remove(&mut after);
                }
            }
            let mut differences = Vec::new();
            json_differences("$", Some(&before), Some(&after), &mut differences);
            differences.retain(|(_, left, right)| match (left, right) {
                (Some(Value::String(b)), Some(Value::String(a))) => !same_text(b, a),
                (Some(mask), Some(now)) => !same_value(mask, now),
                _ => true,
            });
            let Some((path, left, right)) = differences.into_iter().next() else {
                return Ok(unread.get());
            };
            Err(match (left, right) {
                (None, _) => format!("{path} was added"),
                (_, None) => format!("{path} was removed"),
                _ => format!("{path}: {} became {}", shown(left, 80), shown(right, 80)),
            })
        }
        (Body::Text { text: before }, Body::Text { text: after }) if same_text(before, after) => {
            Ok(unread.get())
        }
        (before, after) if before.digest() != after.digest() => Err("body changed".to_owned()),
        _ => Ok(unread.get()),
    }
}

/// Every path where `before` and `after` differ, depth first in key order. A
/// missing field is `None`. Arrays of different lengths differ as a whole.
pub(crate) fn json_differences<'a>(
    path: &str,
    before: Option<&'a Value>,
    after: Option<&'a Value>,
    out: &mut Vec<(String, Option<&'a Value>, Option<&'a Value>)>,
) {
    match (before, after) {
        (Some(Value::Object(left)), Some(Value::Object(right))) => {
            let keys: BTreeSet<&String> = left.keys().chain(right.keys()).collect();
            for key in keys {
                json_differences(&format!("{path}.{key}"), left.get(key), right.get(key), out);
            }
        }
        (Some(Value::Array(left)), Some(Value::Array(right))) if left.len() == right.len() => {
            for (index, (l, r)) in left.iter().zip(right).enumerate() {
                json_differences(&format!("{path}[{index}]"), Some(l), Some(r), out);
            }
        }
        (left, right) if left != right => out.push((path.to_owned(), left, right)),
        _ => {}
    }
}

/// A value as a diff or a divergence shows it, with personal data masked.
/// A number stays: it is a time or a count more often than a card.
pub(crate) fn shown(value: Option<&Value>, chars: usize) -> String {
    let Some(mut value) = value.cloned() else {
        return "absent".into();
    };
    crate::buffer::rules_redactor().mask_output(&mut value);
    value.to_string().chars().take(chars).collect()
}

#[cfg(test)]
mod tests {
    use reproit_record::ErrorIdentity;
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::{capture_with, http_input};

    fn replayed(outcome: Outcome) -> ReplayEnd {
        let handled = outcome.status != 404;
        ReplayEnd::Outcome {
            outcome,
            handled,
            peak_memory_bytes: None,
        }
    }

    fn outcome(status: u16, body: Value) -> Outcome {
        Outcome::new(status, vec![], Body::Json { value: body }, None)
    }

    fn failure(capture_status: u16, error: Option<&str>) -> Capture {
        let mut capture = capture_with(http_input("GET", "/x", Value::Null), vec![], Value::Null);
        let identity = error.map(|frame| ErrorIdentity {
            error_type: "panic".into(),
            frame: frame.into(),
            route: "GET /x".into(),
            function: String::new(),
            message: "boom".into(),
        });
        capture.target.outcome = Outcome::new(capture_status, vec![], Body::Empty, identity);
        capture.expected = capture.target.outcome.clone();
        capture.label = Label::Failure;
        capture
    }

    /// The recorded error of `capture` with another type.
    fn recorded_error(capture: &Capture, error_type: &str) -> Option<ErrorIdentity> {
        let mut error = capture.target.outcome.error.clone()?;
        error.error_type = error_type.into();
        Some(error)
    }

    fn verdict(capture: &Capture, actual: Outcome, ignore: &[IgnoreRule]) -> Verdict {
        compare(capture, &replayed(actual), ignore).verdict
    }

    fn crashed(kind: CrashKind, limit: Option<u64>) -> Capture {
        let mut capture = failure(500, Some("src/a.rs:1"));
        capture.crash = Some(Crash {
            source: reproit_record::CrashSource::Crashed,
            kind,
            memory_limit_bytes: limit,
            peak_memory_bytes: None,
        });
        capture
    }

    fn signal(name: &str) -> CrashKind {
        CrashKind::Signal { name: name.into() }
    }

    #[test]
    fn crash_verdicts() {
        let exited = |kind: CrashKind| ReplayEnd::Exited {
            kind,
            detail: String::new(),
        };
        let segv = crashed(signal("SIGSEGV"), None);
        let still = compare(&segv, &exited(signal("SIGSEGV")), &[]).verdict;
        assert_eq!(still, Verdict::StillFails);
        let other = compare(&segv, &exited(signal("SIGABRT")), &[]).verdict;
        assert_eq!(other, Verdict::DifferentFailure);
        assert_eq!(verdict(&segv, outcome(200, json!({})), &[]), Verdict::Fixed);
        let unknown = crashed(CrashKind::Unknown, None);
        let any = compare(&unknown, &exited(CrashKind::ExitCode { code: 1 }), &[]).verdict;
        assert_eq!(any, Verdict::StillFails);
        // Out of memory: the replayed peak at the limit fails, one byte below does not.
        let oom = crashed(CrashKind::OutOfMemory, Some(1000));
        let peak = |bytes: u64| ReplayEnd::Outcome {
            outcome: outcome(200, json!({})),
            handled: true,
            peak_memory_bytes: Some(bytes),
        };
        assert_eq!(compare(&oom, &peak(1000), &[]).verdict, Verdict::StillFails);
        assert_eq!(compare(&oom, &peak(999), &[]).verdict, Verdict::Fixed);
        let killed = compare(&oom, &exited(signal("SIGKILL")), &[]).verdict;
        assert_eq!(killed, Verdict::StillFails);
        // A capture with no crash treats an ended app as before.
        let plain = failure(500, Some("src/a.rs:1"));
        let ended = compare(&plain, &exited(signal("SIGSEGV")), &[]).verdict;
        assert_eq!(ended, Verdict::DifferentFailure);
        // Replay reached the point where the recording ends (decision 279).
        let at = ReplayEnd::AtCrash("the recording ends before x".into());
        assert_eq!(compare(&segv, &at, &[]).verdict, Verdict::StillFails);
        assert_eq!(compare(&plain, &at, &[]).verdict, Verdict::DifferentFailure);
    }

    #[test]
    fn failure_verdicts() {
        let capture = failure(500, Some("src/a.rs:1"));
        let same = Outcome::new(
            500,
            vec![],
            Body::Empty,
            capture.target.outcome.error.clone(),
        );
        assert_eq!(verdict(&capture, same, &[]), Verdict::StillFails);
        let mut other_error = capture.target.outcome.error.clone().unwrap();
        other_error.frame = "src/b.rs:9".into();
        let other = Outcome::new(500, vec![], Body::Empty, Some(other_error));
        assert_eq!(verdict(&capture, other, &[]), Verdict::DifferentFailure);
        assert_eq!(
            verdict(&capture, outcome(200, json!({})), &[]),
            Verdict::Fixed
        );
        assert_eq!(
            verdict(&capture, outcome(404, json!({})), &[]),
            Verdict::Stale
        );
    }

    #[test]
    fn kept_fixed_failure_is_a_positive_check() {
        let mut capture = failure(500, None);
        (capture.expected, capture.expect) = (outcome(200, json!({"open": 0})), Expect::Kept);
        assert_eq!(
            verdict(&capture, outcome(200, json!({"open": 0})), &[]),
            Verdict::Fixed
        );
        assert_eq!(
            verdict(&capture, outcome(200, json!({"open": 1})), &[]),
            Verdict::Changed
        );
        assert_eq!(
            verdict(&capture, outcome(500, json!({})), &[]),
            Verdict::StillFails
        );
    }

    #[test]
    fn success_verdicts_use_ignore_rules() {
        let mut capture = capture_with(http_input("GET", "/x", Value::Null), vec![], Value::Null);
        capture.expected = outcome(200, json!({"a": 1, "updated_at": "t1"}));
        capture.target.outcome = capture.expected.clone();
        let ignore = [IgnoreRule::try_from("$.updated_at".to_owned()).unwrap()];
        let later = outcome(200, json!({"a": 1, "updated_at": "t2"}));
        assert_eq!(verdict(&capture, later.clone(), &ignore), Verdict::Same);
        let result = compare(&capture, &replayed(later), &[]);
        assert_eq!(result.verdict, Verdict::Changed);
        assert!(result.detail.contains("$.updated_at"), "{}", result.detail);
        assert_eq!(
            verdict(&capture, outcome(400, json!({})), &[]),
            Verdict::Stale
        );
    }

    #[test]
    fn divergence_and_replayability_take_precedence() {
        let mut capture = failure(500, None);
        let diverged = compare(
            &capture,
            &ReplayEnd::Diverged(Divergence::text("database SELECT 2")),
            &[],
        );
        assert_eq!(diverged.verdict, Verdict::Diverged);
        capture.replayability = Replayability::Incomplete {
            reason: "body".into(),
            cut: vec![],
        };
        assert_eq!(
            verdict(&capture, outcome(200, json!({})), &[]),
            Verdict::Incomplete
        );
    }

    /// `port --answer` fills the first call replay stopped at: a prefix
    /// operation runs before the target.
    #[test]
    fn the_first_unrecorded_call_is_where_replay_stopped() {
        let at = |id: &str, name: &str| Divergence {
            reason: format!("env {name}"),
            unrecorded: Some(Unrecorded {
                operation: reproit_record::OperationId::try_from(id.to_owned()).unwrap(),
                call: reproit_record::Call::Env { name: name.into() },
                unread: None,
                found: None,
            }),
        };
        let target = ReplayEnd::Diverged(at("h1", "TARGET"));
        let prefix = ReplayEnd::AfterPrefixDivergence {
            prefix: vec![Divergence::text("no call"), at("h0", "PREFIX")],
            end: Box::new(target.clone()),
        };
        let name = |end: &ReplayEnd| end.unrecorded().map(|u| u.call.summary());
        assert_eq!(name(&target).as_deref(), Some("env TARGET"));
        assert_eq!(name(&prefix).as_deref(), Some("env PREFIX"));
        // The target's call decided the `diverged`, so the output names it.
        let deciding = prefix.deciding().map(|u| u.call.summary());
        assert_eq!(deciding.as_deref(), Some("env TARGET"));
        let crashed = ReplayEnd::Crashed("exit".into());
        assert!(crashed.unrecorded().is_none());
        assert!(
            ReplayEnd::Diverged(Divergence::text("startup diverged"))
                .unrecorded()
                .is_none()
        );
    }

    /// Regression: a changed query in an earlier route made every later
    /// target `diverged` (step 12 trial). Now only verdicts that the ended
    /// operation cannot fake stand.
    #[test]
    fn a_prefix_divergence_keeps_only_verdicts_it_cannot_fake() {
        let after = |end: ReplayEnd| ReplayEnd::AfterPrefixDivergence {
            prefix: vec![Divergence::text("h3 (POST /orders): database update")],
            end: Box::new(end),
        };
        let failing = failure(500, Some("src/a.rs:1"));
        let same_failure = Outcome::new(500, vec![], Body::Empty, failing.expected.error.clone());
        let still = compare(&failing, &after(replayed(same_failure)), &[]);
        assert_eq!(still.verdict, Verdict::StillFails);
        assert!(still.detail.contains("POST /orders"), "{}", still.detail);
        let fixed = compare(&failing, &after(replayed(outcome(200, json!({})))), &[]);
        // The proof step reads a `fixed` (decision 280).
        assert_eq!(fixed.verdict, Verdict::Fixed);
        assert!(fixed.detail.contains("POST /orders"), "{}", fixed.detail);
        let mut success = failure(200, None);
        success.label = Label::Success;
        success.expected = outcome(200, json!({"n": 1}));
        let same = compare(
            &success,
            &after(replayed(outcome(200, json!({"n": 1})))),
            &[],
        );
        assert_eq!(same.verdict, Verdict::Same);
        let changed = compare(
            &success,
            &after(replayed(outcome(200, json!({"n": 2})))),
            &[],
        );
        assert_eq!(changed.verdict, Verdict::Diverged);
        let target_diverged = after(ReplayEnd::Diverged(Divergence::text("cache GET k")));
        assert_eq!(
            compare(&success, &target_diverged, &[]).detail,
            "cache GET k"
        );
        // A kept fixed check holds the outcome of the proven fix: the same
        // outcome stands as `same` does (decision 254). Another does not.
        let mut kept = failing.clone();
        (kept.expected, kept.expect) = (outcome(200, json!({"n": 1})), Expect::Kept);
        let held = compare(&kept, &after(replayed(outcome(200, json!({"n": 1})))), &[]);
        assert_eq!(held.verdict, Verdict::Fixed, "{}", held.detail);
        assert!(held.detail.contains("POST /orders"), "{}", held.detail);
        let other = compare(&kept, &after(replayed(outcome(200, json!({"n": 2})))), &[]);
        assert_eq!(other.verdict, Verdict::Diverged);
    }

    /// Decision 269: a check kept with `--expect-failure` passes only while
    /// replay gives the pinned failure. The recorded failure still fails,
    /// and any other end changes the verdict.
    #[test]
    fn a_pinned_failure_is_fixed_only_while_it_holds() {
        let unavailable = Outcome::new(503, vec![], Body::Empty, None);
        let mut pinned = failure(500, Some("src/a.rs:1"));
        assert_eq!(stated(&pinned), None);
        (pinned.expected, pinned.expect) = (unavailable.clone(), Expect::Kept);
        assert_eq!(stated(&pinned).as_deref(), Some("failure: status 503"));
        assert_eq!(failure_text(&unavailable), "status 503");
        let mut named = unavailable.clone();
        named.error = recorded_error(&pinned, "http_503");
        assert_eq!(failure_text(&named), "status 503");
        let held = compare(&pinned, &replayed(unavailable.clone()), &[]);
        assert_eq!(held.verdict, Verdict::Fixed);
        assert_eq!(held.detail, "expected failure: status 503");
        let recorded = pinned.target.outcome.clone();
        assert_eq!(verdict(&pinned, recorded.clone(), &[]), Verdict::StillFails);
        let gateway = Outcome::new(502, vec![], Body::Empty, None);
        assert_eq!(verdict(&pinned, gateway, &[]), Verdict::DifferentFailure);
        let mut logged = recorded.clone();
        let error = logged.error.as_mut().unwrap();
        (logged.status, error.error_type) = (503, "error_log".into());
        assert_eq!(verdict(&pinned, logged, &[]), Verdict::DifferentFailure);
        let ok = compare(&pinned, &replayed(outcome(200, json!({}))), &[]);
        assert_eq!(ok.verdict, Verdict::Changed, "{}", ok.detail);
        // An error log pins its identity, and a crash still fails as the crash.
        let mut identity = pinned.clone();
        identity.expected = Outcome::new(503, vec![], Body::Empty, recorded.error.clone());
        identity.expected.error.as_mut().unwrap().frame = "src/b.rs:9".into();
        assert_eq!(failure_text(&identity.expected), "status 503: panic");
        let same_place = Outcome::new(503, vec![], Body::Empty, identity.expected.error.clone());
        assert_eq!(verdict(&identity, same_place, &[]), Verdict::Fixed);
        assert_eq!(
            verdict(&identity, unavailable.clone(), &[]),
            Verdict::DifferentFailure
        );
        let mut crash = crashed(signal("SIGKILL"), None);
        (crash.expected, crash.expect) = (unavailable.clone(), Expect::Kept);
        let killed = ReplayEnd::Exited {
            kind: signal("SIGKILL"),
            detail: String::new(),
        };
        assert_eq!(compare(&crash, &killed, &[]).verdict, Verdict::StillFails);
        assert_eq!(verdict(&crash, unavailable.clone(), &[]), Verdict::Fixed);
        // The pinned outcome stands after ended prefix operations, as a kept
        // fixed outcome does.
        let after = ReplayEnd::AfterPrefixDivergence {
            prefix: vec![Divergence::text("h3 (POST /orders): database update")],
            end: Box::new(replayed(unavailable)),
        };
        assert_eq!(compare(&pinned, &after, &[]).verdict, Verdict::Fixed);
    }

    /// Decision 281 (trial 30c): a success that recorded a wrong 404 is kept
    /// with `--expect 200`. The 404 is the bug, so it still fails, and only
    /// the stated status is fixed. It needs a proof as a failure does.
    #[test]
    fn a_stated_status_fails_until_replay_gives_it() {
        let mut wrong = failure(404, None);
        wrong.label = Label::Success;
        assert!(!recorded_failure(&wrong));
        let recorded = wrong.target.outcome.clone();
        assert_eq!(verdict(&wrong, recorded, &[]), Verdict::Same);
        wrong.expect = Expect::Status { status: 200 };
        assert!(recorded_failure(&wrong));
        assert_eq!(stated(&wrong).as_deref(), Some("status 200"));
        let gives = |status| verdict(&wrong, outcome(status, json!({})), &[]);
        assert_eq!(gives(404), Verdict::StillFails);
        assert_eq!(gives(200), Verdict::Fixed);
        assert_eq!(gives(400), Verdict::Changed);
        assert_eq!(gives(500), Verdict::DifferentFailure);
    }

    /// Trial 33 (decision 305): a wrong 200 with an error log. The fix answers
    /// 503 and keeps the log on purpose. A stated outcome decides a kept check
    /// before the identity of the recorded failure does.
    #[test]
    fn a_stated_outcome_with_the_recorded_error_log_passes() {
        let mut wrong = failure(200, Some("server.js:62"));
        let error = wrong.target.outcome.error.clone();
        // Replay gives the recorded error log of each capture.
        let gives = |capture: &Capture, status| {
            let error = capture.target.outcome.error.clone();
            let actual = Outcome::new(status, vec![], Body::Empty, error);
            verdict(capture, actual, &[])
        };
        assert_eq!(gives(&wrong, 503), Verdict::StillFails, "no stated outcome");
        wrong.expect = Expect::Status { status: 503 };
        assert_eq!(gives(&wrong, 503), Verdict::Fixed);
        assert_eq!(gives(&wrong, 200), Verdict::StillFails, "the revert");
        // What `keep` stores after that `fixed`.
        wrong.expected = Outcome::new(503, vec![], Body::Empty, error);
        wrong.expect = Expect::Kept;
        assert_eq!(gives(&wrong, 503), Verdict::Fixed);
        assert_eq!(gives(&wrong, 200), Verdict::StillFails, "the revert");
        // A 201 with an error log that the team states is correct.
        let mut welcome = failure(201, Some("server.js:44"));
        welcome.expect = Expect::Status { status: 201 };
        assert_eq!(gives(&welcome, 201), Verdict::Same);
        // The same error log with another status is the recorded failure.
        assert_eq!(gives(&welcome, 500), Verdict::StillFails);
        welcome.expect = Expect::Kept;
        assert_eq!(gives(&welcome, 201), Verdict::Same);
        // A kept success holds no failure, so the recorded error log fails it.
        let mut fixed = failure(200, Some("server.js:70"));
        fixed.expected = Outcome::new(200, vec![], Body::Empty, None);
        fixed.expect = Expect::Kept;
        assert_eq!(gives(&fixed, 200), Verdict::StillFails);
    }

    #[test]
    fn date_and_secret_headers_are_not_compared() {
        let with = |date: &str, cookie: &str| {
            Outcome::new(
                200,
                vec![
                    ("Date".into(), date.into()),
                    ("set-cookie".into(), cookie.into()),
                ],
                Body::Empty,
                None,
            )
        };
        assert!(compared(&with("a", "x"), &with("b", "y"), &[], None).is_ok());
        let custom = |value: &str| {
            Outcome::new(
                200,
                vec![("x-session-id".into(), value.into())],
                Body::Empty,
                None,
            )
        };
        assert!(compared(&custom("a"), &custom("b"), &[], None).is_ok());
    }

    /// Without the key (a kept check, decision 158), a recorded mask still
    /// sees a change: another mask, or any value that redaction leaves raw,
    /// differs. Only text that the app made from masks cannot be read
    /// (decision 244).
    #[test]
    fn a_mask_without_the_key_differs_from_another_mask_or_a_raw_value() {
        let mask = "redacted-0123456789abcdef0123456789abcdef";
        let expected = outcome(200, json!({"name": mask, "n": 1}));
        let with = |name: Value| outcome(200, json!({"name": name, "n": 1}));
        assert!(compared(&expected, &with(json!(mask)), &[], None).is_ok());
        let other = "redacted-ffffffffffffffffffffffffffffffff";
        let raw = [
            json!(other),
            json!(7),
            json!(true),
            json!(null),
            json!("2026-12-07T10:30:00Z"),
            json!("123e4567-e89b-12d3-a456-426614174000"),
            json!("6f1c-new"),
        ];
        for live in raw {
            let changed = compared(&expected, &with(live.clone()), &[], None);
            assert!(changed.is_err_and(|d| d.starts_with("$.name")), "{live}");
        }
        let made = with(json!(format!("Dear {mask}")));
        assert!(compared(&expected, &made, &[], None).is_ok());
        // In JSON text, the same mask beside one that cannot be read.
        let text = |a: &str, b: &str| outcome(200, json!({"t": format!(r#"["{a}","{b}"]"#)}));
        let recorded = text(mask, mask);
        let live = text(mask, &format!("Dear {mask}"));
        assert!(compared(&recorded, &live, &[], None).is_ok());
        assert!(compared(&recorded, &text(mask, other), &[], None).is_err());
        let changed = outcome(200, json!({"name": "Dear Ann", "n": 2}));
        assert_eq!(
            compared(&expected, &changed, &[], None).unwrap_err(),
            "$.n: 1 became 2"
        );
        let missing = outcome(200, json!({"n": 1}));
        assert!(compared(&expected, &missing, &[], None).is_err());
    }

    /// With the deployment key that made the masks, a masked value is
    /// compared again (decision 158 revisited).
    #[test]
    fn a_mask_from_the_same_key_compares_exactly() {
        let key = crate::redact::checked_key(&[3; 32]).ok();
        let masker = Redactor::with_key(reproit_record::config::Redact::default(), key);
        let expected = outcome(200, json!({"email": masker.mask("ann@corp.io")}));
        let same = outcome(200, json!({"email": "Ann@corp.io"}));
        assert!(compared(&expected, &same, &[], Some(&masker)).is_ok());
        let echoed = expected.clone();
        assert!(compared(&expected, &echoed, &[], Some(&masker)).is_ok());
        let other = outcome(200, json!({"email": "bo@corp.io"}));
        assert!(compared(&expected, &other, &[], Some(&masker)).is_err());
        assert!(compared(&expected, &other, &[], None).is_ok());
    }

    /// Regression (sdk-ts "fastify: record, then replay each capture"): the
    /// app returned `now: Date.now()`, a time that passes the Luhn check.
    /// The card rule stored it as a string mask, and replay of the same
    /// time gave `$.now: "redacted-..." became 1796315793713`.
    #[test]
    fn a_masked_time_from_a_json_number_is_not_a_change() {
        const STAMP: u64 = 1_796_315_793_713;
        let key = crate::redact::checked_key(&[3; 32]).ok();
        let masker = Redactor::with_key(reproit_record::config::Redact::default(), key);
        let mask = masker.mask(&STAMP.to_string());
        let expected = outcome(200, json!({"now": mask, "text": mask}));
        let replayed = outcome(200, json!({"now": STAMP, "text": STAMP.to_string()}));
        assert!(compared(&expected, &replayed, &[], Some(&masker)).is_ok());
        assert!(compared(&expected, &replayed, &[], None).is_ok());
        // A real change of the time is found when the key is the same.
        let later = outcome(200, json!({"now": STAMP + 8, "text": STAMP.to_string()}));
        let found = compared(&expected, &later, &[], Some(&masker)).unwrap_err();
        assert!(found.starts_with("$.now: "), "{found}");
        let later_text = outcome(200, json!({"now": STAMP, "text": (STAMP + 8).to_string()}));
        let found = compared(&expected, &later_text, &[], Some(&masker)).unwrap_err();
        assert!(found.starts_with("$.text: "), "{found}");
        // A kept fixed failure compares the same way: `fixed`, not `changed`.
        let mut capture = failure(500, None);
        capture.expected = expected;
        assert_eq!(verdict(&capture, replayed, &[]), Verdict::Fixed);
    }

    /// Decision 306: an operation at the effect limit replays up to its cut.
    /// A call past the cut is `incomplete`, a run that ends before the cut has
    /// the usual verdict, and a crash target still at its cut reached the crash.
    #[test]
    fn a_replay_past_the_cut_is_incomplete() {
        use crate::matcher::Matcher;
        use reproit_record::limits::EFFECTS_PER_OPERATION;
        use reproit_record::{Call, Effect};
        let clock = Call::Clock {
            source: "monotonic".into(),
        };
        // As trial 33: the app draws fewer random values in replay, and the
        // call that waited at the kill started past the cut.
        let random = Call::Random {
            bytes: 8,
            api: None,
        };
        let drawn = Effect::new(0, random, json!({"ok": "00"}));
        let limit = u32::try_from(EFFECTS_PER_OPERATION).unwrap() - 1;
        let clocks = (1..limit).map(|seq| Effect::new(seq, clock.clone(), json!({"ok": seq})));
        let effects = [drawn].into_iter().chain(clocks);
        let abort = Call::Http {
            method: "POST".into(),
            url: "http://db.test/abort".into(),
            headers: vec![],
            body: Body::Empty,
        };
        let mut waited = Effect::new(limit, abort, Value::Null);
        waited.end = reproit_record::End::Missing { waited_ms: 5_000 };
        let input = http_input("POST", "/x", Value::Null);
        let mut capture = capture_with(input, effects.chain([waited]).collect(), Value::Null);
        let target = capture.target.id.clone();
        capture.replayability = Replayability::Incomplete {
            reason: "more than 1024 effects".into(),
            cut: vec![target.clone()],
        };
        let timer = Call::Timer { delay_ms: 5 };
        let mut matcher = Matcher::new(&capture);
        for _ in 1..limit {
            assert!(matcher.answer(&target, &clock).is_ok());
        }
        let stray = Call::Http {
            method: "GET".into(),
            url: "http://new.test/".into(),
            headers: vec![],
            body: Body::Empty,
        };
        assert!(
            matcher.answer(&target, &stray).is_err(),
            "a new call diverges"
        );
        assert_eq!(
            matcher.past_cut(),
            None,
            "the recording answers up to the cut"
        );
        // A clock read once more than recorded is past the cut: it has no
        // value, and then a timer neither fires nor waits.
        assert!(matcher.answer(&target, &clock).is_err());
        assert!(matcher.answer(&target, &timer).is_err());
        let summary = clock.summary();
        assert_eq!(matcher.past_cut(), Some((&target, summary.as_str())));
        let past = compare(&capture, &ReplayEnd::PastCut("past".into()), &[]);
        assert_eq!(
            (past.verdict, past.detail.as_str()),
            (Verdict::Incomplete, "past")
        );
        // A run that ends before the cut has the usual verdict.
        let before = replayed(Outcome::new(200, vec![], Body::Empty, None));
        assert_eq!(compare(&capture, &before, &[]).verdict, Verdict::Same);
        let whole = Capture {
            replayability: Replayability::Incomplete {
                reason: "body".into(),
                cut: vec![],
            },
            ..capture.clone()
        };
        assert_eq!(compare(&whole, &before, &[]).verdict, Verdict::Incomplete);
        // A crash target still at its cut reached the crash.
        capture.crash = Some(Crash {
            source: reproit_record::CrashSource::Crashed,
            kind: CrashKind::Signal {
                name: "SIGKILL".into(),
            },
            memory_limit_bytes: None,
            peak_memory_bytes: None,
        });
        let mut matcher = Matcher::new(&capture);
        for _ in 1..limit {
            assert!(matcher.answer(&target, &clock).is_ok());
        }
        assert!(matcher.answer(&target, &clock).is_err());
        assert_eq!(matcher.ended(), Some((&target, summary.as_str())));
        assert_eq!(matcher.past_cut(), None);
    }
}
