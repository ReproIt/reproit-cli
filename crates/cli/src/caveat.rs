//! What a verdict alone does not say. A replay can fail for another reason than the recorded one,
//! and a failure can turn into a refused request. Both keep their result and exit code, and get a
//! warning in every output, so that nobody takes them for the recorded bug or for a clean fix.

use reproit_engine::{Hider, like};
use reproit_record::{Capture, CaptureStatus, ErrorIdentity, Outcome};
use serde::Serialize;

use crate::output::outcome_summary;
use crate::replay::Verdict;

/// A failure as the output shows it, with its error masked.
#[derive(Clone, Debug, Serialize)]
pub struct Failure {
    pub status: u16,
    pub error: Option<ErrorIdentity>,
}

/// Set when the replay failed, but not with the recorded failure.
#[derive(Clone, Debug, Serialize)]
pub struct DifferentFailure {
    pub recorded: Failure,
    pub replayed: Failure,
}

/// Compares a `still_fails` replay with the recorded failure. `mask` hides secrets in an error.
#[must_use]
pub fn different_failure(
    capture: &Capture,
    replayed: &Outcome,
    mask: impl Fn(ErrorIdentity) -> ErrorIdentity,
) -> Option<DifferentFailure> {
    let failure = |o: &Outcome| Failure { status: o.status, error: o.shown_error().map(&mask) };
    let (was, now) = (failure(&capture.outcome), failure(replayed));
    let same = if capture.status == CaptureStatus::ProcessCrashed {
        // Replay names the crash itself: the app ended, or never answered.
        now.error.as_ref().is_some_and(|e| matches!(e.kind.as_str(), "app_exited" | "no_response"))
    } else {
        // Without a recorded error only the status can tell two failures apart.
        was.status == now.status
            && was.error.as_ref().is_none_or(|was| {
                let same = |now: &ErrorIdentity| {
                    // An exported capture has a placeholder for the message.
                    let message = stable(&was.message) == stable(&now.message)
                        || like(&was.message, &now.message).is_some();
                    was.kind == now.kind && message
                };
                now.error.as_ref().is_some_and(same)
            })
    };
    (!same).then_some(DifferentFailure { recorded: was, replayed: now })
}

/// The exception text comes from the live app, which gets the exact database replies. So it can hold
/// a secret that no name and no pattern gives away. Text, JSON, and MCP output all print it.
#[must_use]
pub fn mask_error(hider: &Hider, mut error: ErrorIdentity) -> ErrorIdentity {
    hider.text(&mut error.kind);
    hider.text(&mut error.message);
    if let Some(frame) = &mut error.frame {
        hider.text(frame);
    }
    error
}

/// A message without the parts that change from run to run: a word with a digit (an ID, a time, a
/// port, a placeholder) or a masked secret becomes `#`. The frame is not compared, because an
/// edit moves its line.
fn stable(message: &str) -> String {
    let message = message.replace("[REDACTED]", "0");
    let mut out = String::with_capacity(message.len());
    let mut word = String::new();
    for c in message.chars().chain(['\n']) {
        if c.is_alphanumeric() || matches!(c, '_' | '-') {
            word.push(c);
            continue;
        }
        let varies = word.contains(|c: char| c.is_ascii_digit());
        out.push_str(if varies { "#" } else { &word });
        word.clear();
        out.push(c);
    }
    out
}

/// True when the recorded failure became a `4xx` that production did not answer.
#[must_use]
pub fn is_new_client_error(verdict: Verdict, recorded: u16, replayed: Option<u16>) -> bool {
    verdict == Verdict::Fixed && replayed.is_some_and(|s| (400..500).contains(&s) && s != recorded)
}

/// The `warning` of a success check that now fails with a `5xx` on a changed request.
#[must_use]
pub fn masked_input(masked: &str) -> String {
    format!(
        "redaction changed values that the app got ({masked}), so a masked value can be the \
         cause of this failure"
    )
}

/// The `warning` of a `fixed` result on a changed request that no replay has proven.
#[must_use]
pub fn unproven(masked: &str, exported: bool) -> String {
    let way = if exported {
        "If the code without the fix does not fail either, export again and keep the value with \
         `--keep-column NAME` or `--keep-value VALUE`"
    } else {
        "If the code without the fix does not fail either, set `[redact] inbound = false` and \
         record again"
    };
    format!(
        "redaction changed values that the app got ({masked}), and replay has not reproduced the \
         failure with them, so a masked value can be the reason that it did not occur. This is a \
         fix only if a replay on the code without the fix gives still_fails: run that once, then \
         replay the fix again. {way}"
    )
}

/// The `warning` of a proven `fixed` result where the app now redirects a changed request.
#[must_use]
pub fn redirected(status: u16) -> String {
    format!(
        "the app now redirects the request with status {status}. If the fix must accept this \
         request, it is not fixed"
    )
}

/// The sentence for text output and the `warning` field of the JSON.
#[must_use]
pub fn warning(different: Option<&DifferentFailure>, client_error: Option<u16>) -> Option<String> {
    if let Some(DifferentFailure { recorded, .. }) = different {
        let recorded = outcome_summary(Some(recorded.status), recorded.error.as_ref());
        return Some(format!(
            "different failure: the recorded one was {recorded}. This replay does not show \
             whether the recorded bug is fixed"
        ));
    }
    client_error.map(|status| {
        format!(
            "the app now refuses the request with status {status}. If the fix must accept this \
             request, it is not fixed"
        )
    })
}
