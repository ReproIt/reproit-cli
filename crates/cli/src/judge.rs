//! The verdict of a replay from what the app did: its answer, its `end`, and its calls. No
//! process and no clock are here, so that a test can judge any run.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use reproit_engine::{Hider, QueueHub, Replayer, masked_beyond_credentials, masked_fields};
use reproit_record::{Capture, CaptureStatus, ErrorIdentity, Kind, Outcome};

use crate::last_replay::LastReplay;
use crate::proof::Proof;
use crate::queues::{self, QueueNote};
use crate::verdict::{Report, Verdict, pass_note};
use crate::{behavior, caveat, startup, timezone};

/// What a replay is judged by.
pub struct Judge {
    pub capture: Capture,
    /// Diff a bug capture too. A success capture with a recorded response is always diffed.
    pub diff: bool,
    pub ignore_fields: Vec<String>,
    /// Calls to other services of a trace go live to them and never reach the replayer, so the
    /// count of served calls says nothing there.
    pub routed: bool,
    pub replayer: Arc<Replayer>,
    pub queue: Arc<QueueHub>,
    /// The variables that point at a queue stand-in.
    pub queue_vars: Vec<String>,
    /// Hides what `reproit show` hides, in every output of the replay.
    pub hider: Arc<Hider>,
    pub proof: Proof,
}

impl Judge {
    /// The outcome of a request that got the answer `sent`, and the `end` of the shim.
    ///
    /// # Errors
    /// The request got no whole answer, and no failed outcome or divergence explains it.
    pub fn answered(&self, sent: Result<u16>, ended: Option<Outcome>) -> Result<Option<Outcome>> {
        match sent {
            Ok(status) => Ok(Some(ended.unwrap_or_else(|| Outcome::new(status, None)))),
            // No whole answer came, so an `end` that names no failure is false: an SDK can send
            // one when replay drops the connection. An `end` that names one is still a verdict.
            Err(_) if ended.as_ref().is_some_and(Outcome::is_failure) => Ok(ended),
            // A divergence can make the app drop the request, which is still a verdict.
            Err(_) if self.replayer.divergence().is_some() => Ok(None),
            // The recorded request got no answer either, so no answer is the same failure.
            Err(err) if self.capture.status == CaptureStatus::ProcessCrashed => {
                Ok(Some(failed("no_response", format!("{err:#}"))))
            }
            Err(err) => Err(err),
        }
    }

    /// The outcome of a trace hop from the `end` of its shim, if one came. The service that made
    /// the request got the answer, so a missing `end` is the only sign of a hop that hung.
    ///
    /// # Errors
    /// As [`Judge::answered`], for a hop that started the request and never ended it.
    pub fn hop(&self, ended: Option<Outcome>) -> Result<Option<Outcome>> {
        if ended.is_some() || !self.replayer.started() {
            return Ok(ended);
        }
        let id = &self.capture.id;
        self.answered(Err(anyhow!("{id}: the app never ended the request of the trace")), None)
    }

    /// The verdict. `None` with no divergence means that no request reached the app, which only a
    /// trace hop allows. `sockets` are the upstream sockets and the guessed unbound calls.
    ///
    /// # Errors
    /// `outcome` is an error, or a divergence cannot be encoded.
    pub fn report(
        self,
        outcome: Result<Option<Outcome>>,
        (upstream_sockets, guessed_unbound): (u64, u64),
    ) -> Result<Report> {
        // A divergence that kills the app is the cause of its exit, so it stays the verdict and
        // keeps its call key. Without one, the failure to answer is an error.
        let outcome = match outcome {
            Err(_) if self.replayer.divergence().is_some() => None,
            other => other?,
        };
        // Masked here, before the report exists, so text, JSON, and MCP output all get it.
        let divergence = self.replayer.divergence();
        let diverged = divergence
            .clone()
            .map(|d| d.masked(&self.hider))
            .map(|d| serde_json::to_value(d).context("cannot encode the divergence"))
            .transpose()?
            .map(|d| startup::with_hint(timezone::with_hint(d, &self.capture)));
        // A crash capture is fixed only by a real answer, so it needs a 2xx status. So does a
        // success check, which must keep its happy path.
        let success = self.capture.kind == Kind::Success;
        let strict = success || self.capture.status == CaptureStatus::ProcessCrashed;
        let fails = |o: &Outcome| o.is_failure() || (strict && !(200..300).contains(&o.status));
        if let (None, Some(o)) = (&diverged, &outcome)
            && !fails(o)
        {
            refuse_unrecorded(&self.capture, o, &self.hider)?;
            refuse_unjudged(&self.capture, &self.replayer, self.routed, o)?;
            refuse_queue_read(&self.capture, &self.queue, &self.queue_vars)?;
        }
        let diffed = self.diff || (success && self.capture.outcome.response.is_some());
        let behavior = match (&diverged, &outcome) {
            (None, Some(o)) if diffed => {
                let unused = self.replayer.unused_effects();
                behavior::diff(&self.capture, o, unused, &self.ignore_fields, &self.hider)
            }
            _ => None,
        };
        let result = match (&diverged, &outcome) {
            (Some(_), _) => Verdict::Diverged,
            (None, Some(o)) if fails(o) && success => Verdict::Regression,
            (None, Some(_)) if success && behavior.is_some() => Verdict::Regression,
            (None, Some(o)) if fails(o) => Verdict::StillFails,
            (None, Some(_)) if success => Verdict::Pass,
            (None, Some(_)) => Verdict::Fixed,
            (None, None) => Verdict::NotCalled,
        };
        let status = outcome.as_ref().map(|o| o.status);
        let masked = masked_names(&masked_fields(&self.capture), &self.hider);
        refuse_masked(&self.capture, masked.as_deref(), result, status, self.proof.proven)?;
        let mask = |error| caveat::mask_error(&self.hider, error);
        let different_failure = outcome
            .as_ref()
            .filter(|_| result == Verdict::StillFails)
            .and_then(|o| caveat::different_failure(&self.capture, o, mask));
        let same_failure = result == Verdict::StillFails && different_failure.is_none();
        let reproduced =
            self.proof.pristine && masked.is_some() && (same_failure || result == Verdict::Pass);
        let recorded = self.capture.outcome.status;
        let refused = status.filter(|s| caveat::is_new_client_error(result, recorded, Some(*s)));
        let crashed = result == Verdict::Regression && status.is_some_and(|s| s >= 500);
        let redirected = status.filter(|s| {
            let changed = result == Verdict::Fixed && masked.is_some() && *s != recorded;
            changed && (300..400).contains(s)
        });
        let unproven = (result == Verdict::Fixed && !self.proof.proven)
            .then(|| masked_beyond_credentials(&self.capture))
            .and_then(|names| masked_names(&names, &self.hider))
            .map(|names| caveat::unproven(&names, self.capture.op_id.to_string() == "export"));
        let warning = caveat::warning(different_failure.as_ref(), refused)
            .or_else(|| masked.filter(|_| crashed).map(|names| caveat::masked_input(&names)))
            .or_else(|| redirected.map(caveat::redirected))
            .or(unproven);
        let note = pass_note(result, diffed).filter(|_| warning.is_none());
        let messages = self.queue.messages();
        let queue = (messages > 0).then_some(QueueNote { messages, variables: self.queue_vars });
        let unmatched_answers = self.replayer.unmatched_answers();
        Ok(Report {
            result,
            id: self.capture.id.clone(),
            name: self.capture.name,
            capture_status: self.capture.status,
            kind: self.capture.kind,
            status,
            error: outcome.and_then(|o| o.shown_error()).map(mask),
            upstream_sockets,
            different_failure,
            warning,
            note,
            diverged,
            behavior,
            queue,
            transaction_equivalents: self.replayer.tx_equivalents(),
            guessed_unbound,
            unmatched_answers,
            structure: LastReplay::new(self.capture.id, result, divergence.as_ref()),
            proof: self.proof,
            reproduced,
        })
    }
}

/// Refuses a verdict that the replay cannot support. The app answered a non-failure, but
/// the request may never have reached the failing code.
fn refuse_unjudged(
    capture: &Capture,
    replayer: &Replayer,
    routed: bool,
    outcome: &Outcome,
) -> Result<()> {
    let id = &capture.id;
    let status = outcome.status;
    // A fix that skips some recorded calls on purpose still used others. Only an app that
    // made none of them answered before it reached the code that failed. An answer counts as
    // a served call, and a success check is judged by its own diff.
    let recorded = capture.effects.len();
    let early = (200..400).contains(&status) && capture.kind != Kind::Success;
    if early && !routed && recorded > 0 && replayer.calls_served() == 0 {
        bail!(
            "{id}: the app answered {status} without making any of the {recorded} recorded \
             calls, so the replayed request probably never reached the failing code and \
             replay cannot judge the fix. {}",
            way_out(
                capture,
                "Redacted inbound data (a cookie or a token) or state from an earlier request (a \
                 session or an OAuth state held in memory) can cause this. Record with `[redact] \
                 inbound = false`, or seed the state in the app when `REPROIT_MODE` is `replay`"
            )
        );
    }
    Ok(())
}

/// What the user can do about a refusal. An exported file cannot be recorded again, so its way
/// out is another export.
fn way_out<'a>(capture: &Capture, recorded: &'a str) -> &'a str {
    if capture.op_id.to_string() != "export" {
        return recorded;
    }
    "The file holds synthetic values. Export again, and keep a value that the app needs with \
     `--keep-column NAME` or `--keep-value VALUE`"
}

/// `names` of masked values, for a message. `None` when there is none.
fn masked_names(names: &[String], hider: &Hider) -> Option<String> {
    const SHOWN: usize = 8;
    if names.is_empty() {
        return None;
    }
    let mut text = names.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
    hider.known(&mut text);
    let more = names.len().saturating_sub(SHOWN);
    Some(if more > 0 { format!("{text}, and {more} more") } else { text })
}

/// Refuses `fixed` and `regression` when the app refused or redirected a request that redaction
/// changed, since a masked value can be the cause. A status that production answered too is not
/// new, except `401` and `403`, which prove nothing about a request without its secrets. A capture
/// whose failure replay reproduced before is judged: its masked values do not stop that failure.
fn refuse_masked(
    capture: &Capture,
    masked: Option<&str>,
    result: Verdict,
    status: Option<u16>,
    proven: bool,
) -> Result<()> {
    let (Some(masked), Some(status)) = (masked, status) else { return Ok(()) };
    let recorded = capture.outcome.status;
    let auth = matches!(status, 401 | 403);
    let new = status != recorded || auth;
    if !matches!(result, Verdict::Fixed | Verdict::Regression) || !new {
        return Ok(());
    }
    if !(300..500).contains(&status) || (proven && !auth) {
        return Ok(());
    }
    bail!(
        "{}: the app answered {status} to the replayed request, and production answered \
         {recorded}. Redaction changed values that the app got ({masked}), so replay cannot tell \
         whether the code or a masked value is the cause, and gives no verdict. {}",
        capture.id,
        way_out(capture, &advice(capture, masked, auth))
    )
}

/// What gives a verdict after a refusal of a masked request.
fn advice(capture: &Capture, masked: &str, auth: bool) -> String {
    let exact = "set `[redact] inbound = false` and record again";
    if !auth {
        let (code, result) = match capture.kind {
            Kind::Success => ("the code without the change", "pass"),
            Kind::Failure => ("the code without the fix", "still_fails"),
        };
        return format!(
            "Replay this capture once on {code}. If it gives {result}, the masked values do not \
             stop the recorded result, and the next replay gives a verdict. If it does not, \
             {exact}, or give the real reply of a call with `--answer`"
        );
    }
    let mut text = format!("A {} proves nothing without the secrets, so {exact}", "401 or 403");
    // The hook gives replay the recorded claims, which helps only an app that does not use it yet.
    if capture.ticks.auth.is_empty() && masked.contains("header `") {
        text.push_str(", or wrap the token check in the shim verify-auth hook");
    }
    text
}

/// Refuses a fix that can come from a value that replay read live and production did not have. A
/// success check is judged by its own diff, which such a value changes when it matters.
fn refuse_unrecorded(capture: &Capture, outcome: &Outcome, hider: &Hider) -> Result<()> {
    let Some(why) = outcome.unrecorded.as_ref().filter(|_| capture.kind != Kind::Success) else {
        return Ok(());
    };
    let mut why = why.clone();
    hider.text(&mut why);
    bail!("{}: {why}", capture.id)
}

/// Refuses a verdict on code that asked a job queue for data. The queue is not in the capture, so
/// the app did not see what production saw.
fn refuse_queue_read(capture: &Capture, queue: &QueueHub, variables: &[String]) -> Result<()> {
    let Some(command) = queue.first_read() else { return Ok(()) };
    bail!(
        "{}: the app sent {command} to a job queue{}, which is not recorded. The stand-in for \
         it in replay only accepts new jobs, so replay cannot judge the fix. To record a Redis \
         that the app reads, name its variable in `[env] redis`",
        capture.id,
        queues::named(variables)
    )
}

pub(crate) fn failed(kind: &str, message: String) -> Outcome {
    let error = ErrorIdentity { kind: kind.to_owned(), message, frame: None };
    Outcome::new(500, Some(error))
}
