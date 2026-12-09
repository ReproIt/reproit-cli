//! The verdict of one replay. A failure gives `fixed`, `still_fails`, or `different_failure`,
//! a success `same` or `changed`. A failure kept after its fix expects its new outcome (a
//! success, or a pinned failure), so a later wrong one is `changed` or `different_failure`.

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
    /// Prefix operations diverged and were ended, and replay went on. `prefix` holds the
    /// first divergence of each, in order. `end` is what the target then did.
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
        ReplayEnd::Diverged(d) => return Comparison::new(Verdict::Diverged, &d.reason),
        ReplayEnd::PastCut(detail) => return Comparison::new(Verdict::Incomplete, detail),
        ReplayEnd::Exited { kind, detail } if capture.crash.is_some() => {
            return crash_verdict(capture.crash.as_ref(), kind, detail);
        }
        ReplayEnd::AtCrash(detail) if capture.crash.is_some() || capture.cancelled() => {
            let point = capture.crash.as_ref().map_or("cancel", |_| "crash");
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

/// A diverged prefix operation leaves state that can differ from the recording, so only
/// `still_fails`, `same`, and `fixed` stand, else `diverged`. The proof reads a `fixed` (280).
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
    use Verdict::{DifferentFailure, StillFails};
    // Replay has no memory limit, but a host that runs out kills the app.
    // Windows has no SIGKILL: an out-of-memory end there is its own kind.
    let killed = match kind {
        CrashKind::Signal { name } => name == "SIGKILL",
        other => *other == CrashKind::OutOfMemory,
    };
    let same = match crash.map(|crash| &crash.kind) {
        Some(CrashKind::Unknown) => true,
        Some(CrashKind::OutOfMemory) => killed,
        other => other == Some(kind),
    };
    let verdict = if same { StillFails } else { DifferentFailure };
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

/// The input is rejected now: no handler takes it, or a success capture's request no
/// longer validates. A 404 from a handler is an ordinary outcome: a fix can return it.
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

/// The first difference between two outcomes after the ignore rules, or `Ok(true)` when
/// a recorded mask could not be read. With `masker` a recorded mask is compared with the
/// mask of the replayed value, else `read_mask` decides (decision 244).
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
    // JSON text in a string can hold masks too (decision 180). `\r\n` is `\n` (decision 339).
    let same_text = |before: &str, after: &str| {
        let [before, after] = [before, after].map(|text| text.replace("\r\n", "\n"));
        let mask_same = same_value(&before.as_str().into(), &after.as_str().into());
        before == after || mask_same || masked_text_matches(&before, &after, &same_value)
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
mod tests;
