//! A capture: one failed inbound request with everything replay needs to run it again offline.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use crate::id::{CaptureId, OpId, TraceId};
use crate::{Answer, Body, CallKey, Effect, RecordError};

/// The capture format this build writes and reads.
pub const FORMAT: u32 = 1;

/// Size limits. A capture over a limit is dropped at record time and refused at read time.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_effects: usize,
    pub max_body_bytes: usize,
    pub max_ticks: usize,
}

impl Limits {
    pub const DEFAULT: Self =
        Self { max_effects: 2_000, max_body_bytes: 4 * 1024 * 1024, max_ticks: 100_000 };
}

/// The inbound request. `target` is the path and query, as on the request line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

/// What identifies a failure: the exception type, its message, and the first app frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorIdentity {
    pub kind: String,
    pub message: String,
    pub frame: Option<String>,
}

/// The response that the app sent. Recorded for sampled successes and compared on replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

/// How the inbound request ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub status: u16,
    pub error: Option<ErrorIdentity>,
    /// Set by `captureNow`: the app found a silent error, so the op is a failure at any status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_reason: Option<String>,
    /// The response the app sent, when the shim kept it. See [`HttpResponse`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<HttpResponse>,
}

/// The longest `capture_reason`. Shims cut at 1,000 characters, which is at most 4,000 bytes.
const MAX_REASON_BYTES: usize = 4_000;

impl Outcome {
    #[must_use]
    pub fn new(status: u16, error: Option<ErrorIdentity>) -> Self {
        Self { status, error, capture_reason: None, response: None }
    }

    /// A 5xx status, an unhandled exception, or a reason from `captureNow`.
    #[must_use]
    pub fn is_failure(&self) -> bool {
        self.status >= 500 || self.error.is_some() || self.capture_reason.is_some()
    }

    /// The error to show: the exception, else a failed assert as an `assertion` error, because
    /// a failed assert has no exception and its reason stands in for one.
    #[must_use]
    pub fn shown_error(&self) -> Option<ErrorIdentity> {
        self.error.clone().or_else(|| {
            let message = self.capture_reason.clone()?;
            Some(ErrorIdentity { kind: "assertion".to_owned(), message, frame: None })
        })
    }

    /// The outcome of a request that was open when the app process ended.
    #[must_use]
    pub fn process_crashed() -> Self {
        let message = "the app process ended with the request open".to_owned();
        let error = ErrorIdentity { kind: "process_crashed".to_owned(), message, frame: None };
        Self::new(500, Some(error))
    }
}

/// Why a capture exists. Captures from before this field read as `Failed`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureStatus {
    /// The shim sent an `end` with a failed outcome.
    #[default]
    Failed,
    /// The app process ended (crash, kill, or exit) before the request ended.
    ProcessCrashed,
}

/// Where a capture came from. Captures from before this field read as `Recorded`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// `reproit proxy` recorded a real failed request.
    #[default]
    Recorded,
    /// `reproit create` built it from a spec, and replay reproduced the failure before it sealed.
    Authored,
}

impl Origin {
    #[must_use]
    pub fn is_recorded(&self) -> bool {
        *self == Self::Recorded
    }
}

/// What a capture checks. Captures from before this field read as `Failure`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A bug: replay passes when the failure is gone.
    #[default]
    Failure,
    /// A happy path: replay passes while it answers 2xx with no failed `reproit.assert`.
    Success,
}

impl Kind {
    #[must_use]
    pub fn is_failure(&self) -> bool {
        *self == Self::Failure
    }

    /// The tag in lists and check lines.
    #[must_use]
    pub fn tag(self) -> &'static str {
        match self {
            Self::Failure => "[bug]",
            Self::Success => "[success]",
        }
    }
}

/// Values the app read from the clock, the random source, and the environment, in read order.
/// `clock` is Unix time in milliseconds. `rand` values are in `[0, 1)`. `auth` holds the claims
/// that each auth verification returned at record time (`null` when it failed), never a token.
/// `values` holds the in-memory state that each `record_value(name, f)` call read, by name.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ticks {
    pub clock: Vec<f64>,
    pub rand: Vec<f64>,
    pub uuid: Vec<String>,
    pub env: BTreeMap<String, Option<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auth: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, Vec<serde_json::Value>>,
}

/// The longest name of a recorded value, in bytes.
pub const MAX_VALUE_NAME_BYTES: usize = 256;

impl Ticks {
    #[must_use]
    pub fn len(&self) -> usize {
        let values: usize = self.values.values().map(Vec::len).sum();
        let lists = [self.clock.len(), self.rand.len(), self.uuid.len(), self.env.len()];
        lists.iter().sum::<usize>() + self.auth.len() + values
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// # Errors
    /// A value is out of range or over a limit.
    pub fn validate(&self, limits: Limits) -> Result<(), RecordError> {
        RecordError::check_size("ticks", self.len(), limits.max_ticks)?;
        if let Some(bad) = self.clock.iter().find(|v| !v.is_finite() || **v < 0.0) {
            return Err(RecordError::invalid("ticks.clock", bad.to_string()));
        }
        if let Some(bad) = self.rand.iter().find(|v| !(0.0..1.0).contains(*v)) {
            return Err(RecordError::invalid("ticks.rand", bad.to_string()));
        }
        if let Some(bad) = self.uuid.iter().find(|u| !is_uuid(u)) {
            return Err(RecordError::invalid("ticks.uuid", bad.clone()));
        }
        self.validate_values(limits)
    }

    /// An empty list is refused, so that `max_ticks` also bounds the number of names.
    fn validate_values(&self, limits: Limits) -> Result<(), RecordError> {
        for (name, list) in &self.values {
            let bad_name = name.is_empty()
                || name.len() > MAX_VALUE_NAME_BYTES
                || name.chars().any(char::is_control);
            if bad_name || list.is_empty() {
                return Err(RecordError::invalid("ticks.values", name.clone()));
            }
            for value in list {
                let bytes = serde_json::to_vec(value)?.len();
                RecordError::check_size("ticks.values value", bytes, limits.max_body_bytes)?;
            }
        }
        Ok(())
    }
}

fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// One failed inbound request. `effects` are the calls of the operation in arrival order.
/// `boot` are the calls the app made at startup, before its first operation. `support` are
/// calls that any connection may repeat, such as Postgres prepares and Redis `HELLO`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Capture {
    pub format: u32,
    pub id: CaptureId,
    pub recorded_at_ms: u64,
    pub op_id: OpId,
    #[serde(default)]
    pub status: CaptureStatus,
    pub request: HttpRequest,
    pub outcome: Outcome,
    pub effects: Vec<Effect>,
    pub boot: Vec<Effect>,
    pub support: Vec<Effect>,
    pub ticks: Ticks,
    /// The trace that the op was part of, from `x-reproit-trace` or minted at the edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<TraceId>,
    /// The op of the service that called this one, from `x-reproit-parent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_op_id: Option<OpId>,
    /// The service that recorded the capture, from `[trace] service`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Origin::is_recorded")]
    pub origin: Origin,
    #[serde(default, skip_serializing_if = "Kind::is_failure")]
    pub kind: Kind,
    /// Replies by call key, in the `--answer` file shapes. Replay serves them before `effects`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub answers: BTreeMap<CallKey, serde_json::Value>,
    /// A display name only: every command finds a capture by its ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The longest capture name, in characters.
pub const MAX_NAME_CHARS: usize = 80;

/// A trimmed capture name: `None` when empty.
///
/// # Errors
/// The name is over [`MAX_NAME_CHARS`] or holds a control character such as a line break.
pub fn clean_name(raw: &str) -> Result<Option<String>, RecordError> {
    let name = raw.trim();
    if name.chars().count() > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        let why = format!("at most {MAX_NAME_CHARS} characters on one line: {name:?}");
        return Err(RecordError::invalid("name", why));
    }
    Ok(Some(name.to_owned()).filter(|n| !n.is_empty()))
}

/// `name (id)` with a name, else the ID.
#[must_use]
pub fn label(name: Option<&str>, id: &impl std::fmt::Display) -> String {
    name.map_or_else(|| id.to_string(), |name| format!("{name} ({id})"))
}

/// The method of a job capture, which `runOp` records in place of an inbound request.
pub const JOB_METHOD: &str = "JOB";

impl Capture {
    /// True for a job capture: replay starts the app and waits for the job, with no request.
    #[must_use]
    pub fn is_job(&self) -> bool {
        self.request.method == JOB_METHOD
    }

    /// The job name, for a job capture.
    #[must_use]
    pub fn job_name(&self) -> Option<&str> {
        self.is_job().then(|| self.request.target.trim_start_matches('/'))
    }

    /// The parsed `answers`. A capture is validated when it is read, so every answer parses.
    #[must_use]
    pub fn parsed_answers(&self) -> BTreeMap<CallKey, Answer> {
        let parse = |(key, value): (&CallKey, &serde_json::Value)| {
            Answer::parse(key.protocol(), value).ok().map(|answer| (key.clone(), answer))
        };
        self.answers.iter().filter_map(parse).collect()
    }

    /// Reads and validates a capture. The format is checked first so that an old or new
    /// capture gets a clear message instead of a field error.
    ///
    /// # Errors
    /// The JSON is not a valid capture of this format.
    pub fn from_json(bytes: &[u8]) -> Result<Self, RecordError> {
        #[derive(Deserialize)]
        struct Head {
            format: u32,
        }
        let head: Head = serde_json::from_slice(bytes)?;
        if head.format != FORMAT {
            return Err(RecordError::Format { found: head.format, expected: FORMAT });
        }
        let capture: Self = serde_json::from_slice(bytes)?;
        capture.validate(Limits::DEFAULT)?;
        Ok(capture)
    }

    /// # Errors
    /// The capture is not valid.
    pub fn to_json(&self) -> Result<Vec<u8>, RecordError> {
        self.validate(Limits::DEFAULT)?;
        Ok(serde_json::to_vec(self)?)
    }

    /// # Errors
    /// A field is not valid or the capture is over a limit.
    pub fn validate(&self, limits: Limits) -> Result<(), RecordError> {
        if self.format != FORMAT {
            return Err(RecordError::Format { found: self.format, expected: FORMAT });
        }
        let req = &self.request;
        if req.method.is_empty() || !req.method.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(RecordError::invalid("request.method", req.method.clone()));
        }
        if !req.target.starts_with('/') {
            return Err(RecordError::invalid("request.target", req.target.clone()));
        }
        if !(100..=599).contains(&self.outcome.status) {
            return Err(RecordError::invalid("outcome.status", self.outcome.status.to_string()));
        }
        let reason_bytes = self.outcome.capture_reason.as_ref().map_or(0, String::len);
        RecordError::check_size("capture_reason", reason_bytes, MAX_REASON_BYTES)?;
        if self.service.as_ref().is_some_and(|s| s.is_empty() || s.len() > 64) {
            return Err(RecordError::invalid("service", self.service.clone().unwrap_or_default()));
        }
        if let Some(name) = &self.name
            && clean_name(name)?.as_ref() != Some(name)
        {
            return Err(RecordError::invalid("name", name.clone()));
        }
        let count = self.effects.len() + self.boot.len() + self.support.len();
        RecordError::check_size("effects", count, limits.max_effects)?;
        check_body("request.body", &req.body, limits)?;
        if let Some(response) = &self.outcome.response {
            check_body("outcome.response.body", &response.body, limits)?;
        }
        RecordError::check_size("answers", self.answers.len(), limits.max_effects)?;
        for (key, value) in &self.answers {
            Answer::parse(key.protocol(), value)?;
        }
        for effect in self.effects.iter().chain(&self.boot).chain(&self.support) {
            effect.validate()?;
            for body in effect_bodies(effect) {
                check_body("effect body", body, limits)?;
            }
        }
        self.ticks.validate(limits)
    }
}

fn effect_bodies(effect: &Effect) -> Vec<&Body> {
    use crate::{Call, Reply};
    let mut out = Vec::new();
    match &effect.call {
        Call::Http { body, .. } => out.push(body),
        Call::Postgres { steps } => {
            out.extend(steps.iter().flat_map(|s| s.params.iter().flatten()));
        }
        Call::Redis { args } => out.extend(args),
        Call::Mysql { params, .. } => out.extend(params.iter().flatten()),
        Call::Mongo { doc, .. } => out.push(doc),
    }
    match &effect.reply {
        Reply::Http { body, .. } => out.push(body),
        Reply::Postgres { wire }
        | Reply::Redis { wire }
        | Reply::Mysql { wire }
        | Reply::Mongo { wire } => out.push(wire),
    }
    out
}

impl Effect {
    /// The bytes of the call and reply bodies, which is most of what an effect holds in memory.
    #[must_use]
    pub fn body_bytes(&self) -> usize {
        effect_bodies(self).iter().map(|b| b.len()).sum()
    }
}

fn check_body(what: &'static str, body: &Body, limits: Limits) -> Result<(), RecordError> {
    RecordError::check_size(what, body.len(), limits.max_body_bytes)?;
    body.to_bytes().map(drop)
}
