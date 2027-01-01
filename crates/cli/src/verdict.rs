//! The verdict of a replay, and the report that text, JSON, and MCP output show.

use reproit_engine::TxEquivalent;
use reproit_record::{CallKey, CaptureId, CaptureStatus, ErrorIdentity, Kind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::behavior::Behavior;
use crate::caveat::DifferentFailure;
use crate::last_replay::LastReplay;
use crate::proof::Proof;
use crate::queues::QueueNote;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Fixed,
    StillFails,
    Diverged,
    /// A success check still answers 2xx with no failed assert.
    Pass,
    /// A success check now fails, answers non-2xx, or fails an assert.
    Regression,
    /// Trace replay only: no request reached this service, so its failure cannot occur.
    NotCalled,
}

impl Verdict {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::StillFails => "still_fails",
            Self::Diverged => "diverged",
            Self::NotCalled => "not_called",
            Self::Pass => "pass",
            Self::Regression => "regression",
        }
    }

    #[must_use]
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Fixed | Self::NotCalled | Self::Pass => 0,
            Self::StillFails | Self::Regression => 1,
            Self::Diverged => 3,
        }
    }
}

/// One replay result, in the JSON shape of docs/protocol.md.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub result: Verdict,
    pub id: CaptureId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub capture_status: CaptureStatus,
    pub kind: Kind,
    pub status: Option<u16>,
    pub error: Option<ErrorIdentity>,
    pub upstream_sockets: u64,
    /// The replay failed, but not with the recorded failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub different_failure: Option<DifferentFailure>,
    /// What the result alone does not say. See `caveat.rs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// What a passing result shows. See [`pass_note`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diverged: Option<Value>,
    /// What differs from the recorded response and writes. See `behavior.rs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behavior: Option<Behavior>,
    /// The messages that a local stand-in for a job queue took. They are not compared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueNote>,
    /// The transaction commands that replay matched in another spelling than the recorded one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub transaction_equivalents: Vec<TxEquivalent>,
    /// See `StatsSnapshot::guessed_unbound`. `create` refuses a failure that this may explain.
    #[serde(skip)]
    pub guessed_unbound: u64,
    /// Answers that no call of the replay matched. `keep` warns about the ones it was given.
    #[serde(skip)]
    pub unmatched_answers: Vec<CallKey>,
    /// What `reproit bugreport` may show of this replay.
    #[serde(skip)]
    pub structure: LastReplay,
    /// What the run knew about the proof of its capture.
    #[serde(skip)]
    pub proof: Proof,
    /// The run reproduced the recorded result of a masked capture, so it is a proof.
    #[serde(skip)]
    pub reproduced: bool,
}

impl Report {
    /// The printed answer commands load the sink capture. A kept check often has none (CI,
    /// another machine), so its commands put the answer into the kept check.
    pub(crate) fn answer_into_kept_check(&mut self) {
        let Some(diverged) = &mut self.diverged else { return };
        let from = format!("reproit {} ", self.id);
        let to = format!("reproit keep --update {} ", self.id);
        for field in ["answer", "answer_template"] {
            if let Some(command) = diverged[field].as_str() {
                diverged[field] = command.replacen(&from, &to, 1).into();
            }
        }
    }
}

/// What a pass shows. A success check only compares with a recording, so its pass must not read
/// as proof that the code is correct. `compared` is false when the capture holds no response.
#[must_use]
pub fn pass_note(result: Verdict, compared: bool) -> Option<&'static str> {
    match (result, compared) {
        (Verdict::Fixed, _) => Some("bug fixed"),
        (Verdict::Pass, true) => Some(
            "UNCHANGED, matches the recorded baseline. This does not show that the behavior is \
             correct, so verify the expected behavior",
        ),
        (Verdict::Pass, false) => Some(
            "answers 2xx with no failed assert. No recorded response exists to compare, so \
             verify the expected behavior",
        ),
        _ => None,
    }
}
