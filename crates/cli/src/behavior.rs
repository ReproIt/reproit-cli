//! The behavioral diff of a replay: what the app answered and wrote now, against what the
//! capture recorded. Every value shown is masked first, because the replayed response comes
//! from the live app and no record-time redaction has seen it.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use reproit_engine::{KeyedCall, Redactor};
use reproit_record::{Body, Call, Capture, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::output::call_line;

/// The most field differences listed. More only repeat the same finding.
const MAX_FIELDS: usize = 50;
const MAX_SHOWN_CHARS: usize = 2_000;
const MAX_IGNORE_FIELDS: usize = 1_000;
const REDACTED: &str = "[REDACTED]";

/// `[check]`: how a success check compares the response.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Check {
    /// JSON paths (`$.created_at`, `$.items[0].id`) that the response diff skips, with
    /// everything below them.
    pub ignore_response_fields: Vec<String>,
}

impl Check {
    /// # Errors
    /// An entry is not a path that starts with `$`, or there are too many.
    pub fn validate(&self) -> Result<()> {
        let fields = &self.ignore_response_fields;
        if fields.len() > MAX_IGNORE_FIELDS {
            bail!("[check] ignore_response_fields has over {MAX_IGNORE_FIELDS} entries");
        }
        if let Some(bad) = fields.iter().find(|f| !f.starts_with('$')) {
            bail!("[check] ignore_response_fields entry {bad:?} must be a path like $.a.b[0]");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusDiff {
    pub recorded: u16,
    pub replayed: u16,
}

/// A JSON path whose value differs. `null` is a side that has no such value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDiff {
    pub path: String,
    pub recorded: Option<Value>,
    pub replayed: Option<Value>,
}

/// Bodies that are not both JSON, as text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyDiff {
    pub recorded: String,
    pub replayed: String,
}

/// A recorded write that replay never made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingWrite {
    pub key: String,
    pub call: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Behavior {
    pub status: Option<StatusDiff>,
    pub fields: Vec<FieldDiff>,
    pub body: Option<BodyDiff>,
    pub missing_writes: Vec<MissingWrite>,
}

impl Behavior {
    fn is_empty(&self) -> bool {
        self.status.is_none()
            && self.fields.is_empty()
            && self.body.is_none()
            && self.missing_writes.is_empty()
    }

    /// One line per difference, for text and markdown output.
    #[must_use]
    pub fn items(&self) -> Vec<String> {
        let mut items = Vec::new();
        if let Some(s) = &self.status {
            items.push(format!("status: recorded {}, replayed {}", s.recorded, s.replayed));
        }
        let show = |v: &Option<Value>| {
            v.as_ref().map_or("<absent>".to_owned(), |v| cut(&v.to_string(), 200))
        };
        for f in &self.fields {
            let (rec, live) = (show(&f.recorded), show(&f.replayed));
            items.push(format!("{}: recorded {rec}, replayed {live}", f.path));
        }
        if let Some(b) = &self.body {
            items.push(format!("body: recorded {:?}, replayed {:?}", b.recorded, b.replayed));
        }
        for w in &self.missing_writes {
            items.push(format!("missing write: {} ({})", w.call, w.key));
        }
        items
    }
}

/// The diff of the replayed `outcome` against the capture, or `None` when they agree.
/// `unused` are the recorded op-phase effects that replay never consumed.
#[must_use]
pub fn diff(
    capture: &Capture,
    outcome: &Outcome,
    unused: Vec<KeyedCall>,
    ignore: &[String],
    redactor: &Redactor,
) -> Option<Behavior> {
    let mut behavior = Behavior::default();
    if capture.outcome.status != outcome.status {
        behavior.status =
            Some(StatusDiff { recorded: capture.outcome.status, replayed: outcome.status });
    }
    // Without a response on either side (an old capture or an old shim) there is nothing to compare.
    if let (Some(rec), Some(live)) = (&capture.outcome.response, &outcome.response) {
        let (rec, live) = (masked(redactor, &rec.body), masked(redactor, &live.body));
        match (json(&rec), json(&live)) {
            (Some(a), Some(b)) => walk(&mut behavior.fields, "$", Some(&a), Some(&b), ignore),
            _ if rec != live && !rec.as_text().is_some_and(is_redacted) => {
                behavior.body = Some(BodyDiff { recorded: shown(&rec), replayed: shown(&live) });
            }
            _ => {}
        }
    }
    for mut missing in unused.into_iter().filter(|m| m.call.is_write()) {
        redactor.mask_call(&mut missing.call);
        let (key, call) = (missing.key.to_string(), call_line(&missing.call));
        behavior.missing_writes.push(MissingWrite { key, call });
    }
    (!behavior.is_empty()).then_some(behavior)
}

/// The body with secrets masked, by the same rules as an HTTP call body.
fn masked(redactor: &Redactor, body: &Body) -> Body {
    let mut call = Call::Http {
        method: String::new(),
        url: String::new(),
        headers: Vec::new(),
        body: body.clone(),
    };
    redactor.mask_call(&mut call);
    match call {
        Call::Http { body, .. } => body,
        _ => Body::default(),
    }
}

fn json(body: &Body) -> Option<Value> {
    serde_json::from_str(body.as_text()?).ok()
}

fn shown(body: &Body) -> String {
    match body {
        Body::Text(text) => cut(text, MAX_SHOWN_CHARS),
        Body::B64(b64) => format!("<{} bytes, base64 {}>", body.len(), cut(b64, 24)),
    }
}

fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

/// True when record-time redaction (`tok_<16 hex>`) or masking changed the text. Its exact
/// value is gone, so it cannot be compared.
fn is_redacted(text: &str) -> bool {
    let placeholder = |at: usize| {
        let hex = text.get(at + 4..at + 20);
        hex.is_some_and(|h| h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    };
    text.contains(REDACTED) || text.match_indices("tok_").any(|(at, _)| placeholder(at))
}

fn ignored(path: &str, ignore: &[String]) -> bool {
    let below = |i: &str| path.strip_prefix(i).is_some_and(|r| r.starts_with(['.', '[']));
    ignore.iter().any(|i| path == i || below(i))
}

fn walk(
    out: &mut Vec<FieldDiff>,
    path: &str,
    rec: Option<&Value>,
    live: Option<&Value>,
    ignore: &[String],
) {
    if out.len() >= MAX_FIELDS || ignored(path, ignore) {
        return;
    }
    match (rec, live) {
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            let keys: BTreeSet<_> = a.keys().chain(b.keys()).collect();
            for key in keys {
                walk(out, &format!("{path}.{key}"), a.get(key), b.get(key), ignore);
            }
        }
        (Some(Value::Array(a)), Some(Value::Array(b))) => {
            for i in 0..a.len().max(b.len()) {
                walk(out, &format!("{path}[{i}]"), a.get(i), b.get(i), ignore);
            }
        }
        (Some(a), Some(b)) if a == b => {}
        (Some(Value::String(text)), _) if is_redacted(text) => {}
        _ => out.push(FieldDiff {
            path: path.to_owned(),
            recorded: rec.cloned(),
            replayed: live.cloned(),
        }),
    }
}
