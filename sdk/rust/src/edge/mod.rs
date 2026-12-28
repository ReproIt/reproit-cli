//! In-process capture for Cloudflare Workers (Rust, `wasm32-unknown-unknown`), with no
//! `reproit proxy` sidecar. Enable the `edge` feature.
//!
//! An [`EdgeRecorder`] holds the capture key (`REPROIT_KEY`, 64 hex digits), the Cloud URL, the
//! org API key, and the service name. Each request starts an [`EdgeOp`] that records the
//! inbound request, the clock, random, UUID, and app values it read, and each outbound HTTP
//! call. [`EdgeOp::finish`] returns a [`SealedCapture`] only for a failure (status 500 or more,
//! an error, or a `capture_now` reason). The bytes are the sealed `RPIT1` capture that the
//! proxy writes: redacted with the engine rules, then XChaCha20-Poly1305 under the key.
//! [`EdgeRecorder::upload`] sends it to Repro It Cloud through your [`Transport`].
//!
//! ```ignore
//! let key = env.secret("REPROIT_KEY")?.to_string();
//! let recorder = EdgeRecorder::new(&key, CLOUD, &api_key, "api")?;
//! let now = Date::now().as_millis() as f64;
//! let mut op = recorder.start(req.method().as_ref(), &target, &headers, &body, now);
//! // ... handle the request, calling op.record_http(..) after each fetch ...
//! if let Some(sealed) = op.finish(status, None) {
//!     let (recorder, transport) = (recorder.clone(), WorkerTransport);
//!     ctx.wait_until(async move {
//!         if let Err(e) = recorder.upload(sealed, &transport).await { console_error!("{e}"); }
//!     });
//! }
//! ```
//!
//! Time comes from the caller (`Date::now`), because `std::time` panics on Workers. A capture
//! over a limit (2,000 effects, 4 MiB a body, 100,000 ticks) is dropped, as in the engine.

mod upload;

use reproit_capsule::{Cipher, Redactor, try_random};
use reproit_record::{
    Body, Call, Capture, CaptureId, CaptureStatus, Effect, ErrorIdentity, FORMAT, HttpRequest,
    Kind, Limits, OpId, Origin, Outcome, Reply, Ticks, TraceId, is_value_name,
};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::snapshot;

pub use upload::Transport;

const MAX_EFFECTS: usize = Limits::DEFAULT.max_effects;
const MAX_BODY_BYTES: usize = Limits::DEFAULT.max_body_bytes;
const MAX_TICKS: usize = Limits::DEFAULT.max_ticks;
type Headers = Vec<(String, String)>;
const MAX_REASON_CHARS: usize = 1_000;
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "expect",
    "x-reproit-op",
];

/// The exception that ended an op: its type, message, and first app frame.
#[derive(Clone, Debug)]
pub struct EdgeError {
    pub kind: String,
    pub message: String,
    pub frame: Option<String>,
}

/// A sealed capture ready for [`EdgeRecorder::upload`].
#[derive(Debug)]
pub struct SealedCapture {
    pub id: String,
    pub bytes: Vec<u8>,
    pub metadata: Value,
}

#[derive(Clone)]
pub struct EdgeRecorder {
    cipher: Cipher,
    cloud: String,
    api_key: String,
    service: Option<String>,
}

impl std::fmt::Debug for EdgeRecorder {
    // The keys must never reach a log through a debug print.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EdgeRecorder({})", self.cloud)
    }
}

impl EdgeRecorder {
    /// Spaces and newlines around `key_hex` are ignored.
    ///
    /// # Errors
    /// `key_hex` is not 64 hex digits.
    pub fn new(key_hex: &str, cloud: &str, api_key: &str, service: &str) -> Result<Self, String> {
        let cipher = Cipher::from_hex(key_hex).map_err(|_| {
            "capture is OFF: REPROIT_KEY is missing or is not 64 hex characters. \
             Copy it from .reproit/local.key."
        })?;
        let service = Some(service.to_owned()).filter(|s| (1..=64).contains(&s.len()));
        let cloud = cloud.trim_end_matches('/').to_owned();
        Ok(Self { cipher, cloud, api_key: api_key.to_owned(), service })
    }

    /// Starts the op of one inbound request. `target` is the path and query, `now_ms` is
    /// `Date.now()`. `x-reproit-op`, `x-reproit-trace`, and `x-reproit-parent` headers are
    /// honored when valid. Without an OS random source the op records nothing.
    #[must_use]
    pub fn start(
        &self,
        method: &str,
        target: &str,
        headers: &[(String, String)],
        body: &[u8],
        now_ms: f64,
    ) -> EdgeOp {
        let header = |name: &str| {
            let found = headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name));
            found.map(|(_, v)| v.trim().to_owned())
        };
        let minted = |len: usize| try_random::<16>().map(|b| hex::encode(b)[..len].to_owned());
        let op = header("x-reproit-op").and_then(|v| OpId::try_from(v).ok());
        let trace = header("x-reproit-trace").and_then(|v| TraceId::try_from(v).ok());
        let op = op.or_else(|| OpId::try_from(minted(16)?).ok());
        let trace = trace.or_else(|| TraceId::try_from(minted(32)?).ok());
        let request = HttpRequest {
            method: method.to_ascii_uppercase(),
            target: target.to_owned(),
            headers: headers.to_vec(),
            body: Body::from_bytes(body),
        };
        // `as` saturates a negative or NaN clock to 0.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let started_ms = now_ms as u64;
        let overflow = op.is_none() || trace.is_none() || body.len() > MAX_BODY_BYTES;
        EdgeOp {
            recorder: self.clone(),
            ids: op.zip(trace),
            parent: header("x-reproit-parent").and_then(|v| OpId::try_from(v).ok()),
            started_ms,
            request,
            effects: Vec::new(),
            ticks: Ticks::default(),
            reason: None,
            overflow,
        }
    }
}

/// One inbound request being recorded.
pub struct EdgeOp {
    recorder: EdgeRecorder,
    ids: Option<(OpId, TraceId)>,
    parent: Option<OpId>,
    started_ms: u64,
    request: HttpRequest,
    effects: Vec<Effect>,
    ticks: Ticks,
    reason: Option<String>,
    overflow: bool,
}

impl EdgeOp {
    /// The op ID, for the `x-reproit-op` header of outbound calls to other Repro It services.
    #[must_use]
    pub fn id(&self) -> &str {
        self.ids.as_ref().map_or("", |(op, _)| op.as_str())
    }

    fn tick<T>(&mut self, push: impl FnOnce(&mut Ticks) -> T) -> T {
        self.overflow |= self.ticks.len() >= MAX_TICKS;
        push(&mut self.ticks)
    }

    /// Records and returns `now_ms` (Unix milliseconds from `Date.now()`).
    pub fn clock(&mut self, now_ms: f64) -> f64 {
        self.tick(|t| t.clock.push(now_ms));
        now_ms
    }

    /// A random float in `[0, 1)`, recorded.
    pub fn rand(&mut self) -> f64 {
        let bits = u64::from_le_bytes(try_random::<8>().unwrap_or_default());
        // The mantissa of a float in [1, 2) gives [0, 1) without a lossy cast.
        let value = f64::from_bits(0x3ff0_0000_0000_0000 | (bits >> 12)) - 1.0;
        self.tick(|t| t.rand.push(value));
        value
    }

    /// A random UUID v4, recorded.
    pub fn uuid(&mut self) -> String {
        let mut b = try_random::<16>().unwrap_or_default();
        b[6] = (b[6] & 0x0f) | 0x40;
        b[8] = (b[8] & 0x3f) | 0x80;
        let h = hex::encode(b);
        let uuid = format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]);
        self.tick(|t| t.uuid.push(uuid.clone()));
        uuid
    }

    /// Records the claims that an auth check returned (`null` when it failed), never a token.
    /// Claims nested deeper than 100 levels are recorded as `null`.
    pub fn record_auth(&mut self, claims: Value) {
        let claims = snapshot::bounded(claims).unwrap_or_else(|why| {
            snapshot::warn("the auth claims", &why);
            Value::Null
        });
        self.tick(|t| t.auth.push(claims));
    }

    /// Records what the app read from in-memory state under `name`. A name that is empty, over
    /// 256 bytes, or holds a control character is never recorded. A value nested deeper than 100
    /// levels is not recorded, and the capture says so.
    pub fn record_value(&mut self, name: &str, value: Value) {
        let valid = is_value_name(name);
        let value = snapshot::bounded(value).unwrap_or_else(|why| {
            snapshot::warn(&format!("the value {name:?}"), &why);
            snapshot::marker(&why)
        });
        if valid && value.to_string().len() <= MAX_BODY_BYTES {
            self.tick(|t| t.values.entry(name.to_owned()).or_default().push(value));
        } else if valid {
            self.overflow = true;
        }
    }

    /// Records one outbound HTTP call and its reply. `url` is `scheme://host[:port]path?query`
    /// without a default port, as the proxy writes it. Hop-by-hop headers and `x-reproit-op`
    /// are dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn record_http(
        &mut self,
        method: &str,
        url: &str,
        req_headers: &[(String, String)],
        req_body: &[u8],
        status: u16,
        resp_headers: &[(String, String)],
        resp_body: &[u8],
    ) {
        if self.effects.len() >= MAX_EFFECTS || req_body.len().max(resp_body.len()) > MAX_BODY_BYTES
        {
            self.overflow = true;
            return;
        }
        let call = Call::Http {
            method: method.to_owned(),
            url: url.to_owned(),
            headers: clean(req_headers),
            body: Body::from_bytes(req_body),
        };
        let (headers, body) = (clean(resp_headers), Body::from_bytes(resp_body));
        let reply = Reply::Http { status, headers, body, trailers: Vec::new() };
        self.effects.push(Effect::new(call, reply));
    }

    /// Marks the op for a capture with `reason`, also at status 2xx. The first reason wins.
    pub fn capture_now(&mut self, reason: &str) {
        let reason = || reason.chars().take(MAX_REASON_CHARS).collect();
        self.reason.get_or_insert_with(reason);
    }

    /// A false `condition` calls [`Self::capture_now`] with `reason`. It never panics.
    pub fn assert(&mut self, condition: bool, reason: &str) {
        if !condition {
            self.capture_now(reason);
        }
    }

    /// Marks a code path that must not run. It never panics.
    pub fn unreachable(&mut self, reason: &str) {
        self.capture_now(reason);
    }

    /// Ends the op. `None` for a success, an op over a limit, or an invalid request. Never
    /// panics, so a recorder fault cannot fail the app.
    #[must_use]
    pub fn finish(self, status: u16, error: Option<EdgeError>) -> Option<SealedCapture> {
        let error =
            error.map(|e| ErrorIdentity { kind: e.kind, message: e.message, frame: e.frame });
        let mut outcome = Outcome::new(status, error);
        outcome.capture_reason = self.reason;
        // An invalid request or status ends at `to_json`, which validates the capture.
        if !outcome.is_failure() || self.overflow {
            return None;
        }
        let (op_id, trace_id) = self.ids?;
        let id = CaptureId::new(self.started_ms, u32::from_le_bytes(try_random()?));
        let mut capture = Capture {
            format: FORMAT,
            id,
            recorded_at_ms: self.started_ms,
            op_id,
            status: CaptureStatus::Failed,
            request: self.request,
            job: None,
            outcome,
            effects: self.effects,
            boot: Vec::new(),
            support: Vec::new(),
            ticks: self.ticks,
            trace_id: Some(trace_id),
            parent_op_id: self.parent,
            service: self.recorder.service.clone(),
            origin: Origin::Recorded,
            kind: Kind::Failure,
            answers: BTreeMap::new(),
            name: None,
            backend_env: None,
            // Workers always run in UTC.
            timezone: Some("UTC".to_owned()),
            python_hash_seed: None,
            kept_secrets: BTreeMap::new(),
        };
        let redactor = Redactor::new(&[], &[]);
        redactor.redact_with_key(&mut capture, try_random()?);
        let bytes = self.recorder.cipher.try_seal(&capture.to_json().ok()?)?;
        let metadata = reproit_capsule::metadata(&redactor, &capture);
        Some(SealedCapture { metadata, id: capture.id.into(), bytes })
    }
}

fn clean(headers: &[(String, String)]) -> Headers {
    let named: Vec<String> = headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, v)| v.split(',').map(|t| t.trim().to_ascii_lowercase()))
        .collect();
    let keep = |name: &str| {
        let lower = name.to_ascii_lowercase();
        !HOP_BY_HOP.contains(&lower.as_str()) && !named.contains(&lower)
    };
    headers.iter().filter(|(n, _)| keep(n)).cloned().collect()
}
