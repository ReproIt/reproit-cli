//! A capture: one failed inbound request with everything replay needs to run it again offline.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Body, Effect, RecordError};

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
    pub const DEFAULT: Self = Self {
        max_effects: 2_000,
        max_body_bytes: 4 * 1024 * 1024,
        max_ticks: 100_000,
    };
}

/// An operation ID: 1 to 64 characters of `[A-Za-z0-9_-]`. Shims make it, and it travels in the
/// `x-reproit-op` header and in `/*reproit:<op>*/` SQL comments.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OpId(String);

impl OpId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for OpId {
    type Error = RecordError;

    fn try_from(value: String) -> Result<Self, RecordError> {
        let ok = (1..=64).contains(&value.len())
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if ok {
            Ok(Self(value))
        } else {
            Err(RecordError::invalid("op id", value))
        }
    }
}

impl From<OpId> for String {
    fn from(id: OpId) -> Self {
        id.0
    }
}

/// A capture ID: `f-<13-digit unix ms>-<8 hex>`, for example `f-1797166492921-18bb0d50`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CaptureId(String);

impl CaptureId {
    /// The ID for a capture recorded at `unix_ms` with 32 random bits.
    #[must_use]
    pub fn new(unix_ms: u64, random: u32) -> Self {
        Self(format!("f-{unix_ms:013}-{random:08x}"))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CaptureId {
    type Error = RecordError;

    fn try_from(value: String) -> Result<Self, RecordError> {
        let parts: Vec<&str> = value.split('-').collect();
        let ok = parts.len() == 3
            && parts[0] == "f"
            && parts[1].len() == 13
            && parts[1].bytes().all(|b| b.is_ascii_digit())
            && parts[2].len() == 8
            && parts[2]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(Self(value))
        } else {
            Err(RecordError::invalid("capture id", value))
        }
    }
}

impl From<CaptureId> for String {
    fn from(id: CaptureId) -> Self {
        id.0
    }
}

impl std::fmt::Display for CaptureId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The inbound request. `target` is the path and query, as on the request line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

/// What identifies a failure: the exception type, its message, and the first app frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorIdentity {
    pub kind: String,
    pub message: String,
    pub frame: Option<String>,
}

/// How the inbound request ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub status: u16,
    pub error: Option<ErrorIdentity>,
}

impl Outcome {
    /// A 5xx status or an unhandled exception.
    #[must_use]
    pub fn is_failure(&self) -> bool {
        self.status >= 500 || self.error.is_some()
    }
}

/// Values the app read from the clock, the random source, and the environment, in read order.
/// `clock` is Unix time in milliseconds. `rand` values are in `[0, 1)`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Ticks {
    pub clock: Vec<f64>,
    pub rand: Vec<f64>,
    pub uuid: Vec<String>,
    pub env: BTreeMap<String, Option<String>>,
}

impl Ticks {
    #[must_use]
    pub fn len(&self) -> usize {
        self.clock.len() + self.rand.len() + self.uuid.len() + self.env.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// # Errors
    /// A value is out of range or over a limit.
    pub fn validate(&self, limits: Limits) -> Result<(), RecordError> {
        if self.len() > limits.max_ticks {
            return Err(RecordError::TooLarge {
                what: "ticks",
                size: self.len(),
                limit: limits.max_ticks,
            });
        }
        if let Some(bad) = self.clock.iter().find(|v| !v.is_finite() || **v < 0.0) {
            return Err(RecordError::invalid("ticks.clock", bad.to_string()));
        }
        if let Some(bad) = self.rand.iter().find(|v| !(0.0..1.0).contains(*v)) {
            return Err(RecordError::invalid("ticks.rand", bad.to_string()));
        }
        if let Some(bad) = self.uuid.iter().find(|u| !is_uuid(u)) {
            return Err(RecordError::invalid("ticks.uuid", bad.clone()));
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
#[serde(deny_unknown_fields)]
pub struct Capture {
    pub format: u32,
    pub id: CaptureId,
    pub recorded_at_ms: u64,
    pub op_id: OpId,
    pub request: HttpRequest,
    pub outcome: Outcome,
    pub effects: Vec<Effect>,
    pub boot: Vec<Effect>,
    pub support: Vec<Effect>,
    pub ticks: Ticks,
}

impl Capture {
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
            return Err(RecordError::Format {
                found: head.format,
                expected: FORMAT,
            });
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
            return Err(RecordError::Format {
                found: self.format,
                expected: FORMAT,
            });
        }
        let req = &self.request;
        if req.method.is_empty() || !req.method.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err(RecordError::invalid("request.method", req.method.clone()));
        }
        if !req.target.starts_with('/') {
            return Err(RecordError::invalid("request.target", req.target.clone()));
        }
        if !(100..=599).contains(&self.outcome.status) {
            return Err(RecordError::invalid(
                "outcome.status",
                self.outcome.status.to_string(),
            ));
        }
        let count = self.effects.len() + self.boot.len() + self.support.len();
        if count > limits.max_effects {
            return Err(RecordError::TooLarge {
                what: "effects",
                size: count,
                limit: limits.max_effects,
            });
        }
        check_body("request.body", &req.body, limits)?;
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
    }
    match &effect.reply {
        Reply::Http { body, .. } => out.push(body),
        Reply::Postgres { wire } | Reply::Redis { wire } => out.push(wire),
    }
    out
}

fn check_body(what: &'static str, body: &Body, limits: Limits) -> Result<(), RecordError> {
    if body.len() > limits.max_body_bytes {
        return Err(RecordError::TooLarge {
            what,
            size: body.len(),
            limit: limits.max_body_bytes,
        });
    }
    body.to_bytes().map(drop)
}
