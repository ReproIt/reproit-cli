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
//!     ctx.wait_until(async move { let _ = recorder.upload(sealed, &transport).await; });
//! }
//! ```
//!
//! Time comes from the caller (`Date::now`), because `std::time` panics on Workers. A capture
//! over a limit (2,000 effects, 4 MiB a body, 100,000 ticks) is dropped, as in the engine.

mod model;
mod redact;
mod upload;

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use serde_json::Value;

use model::{Body, Call, Capture, Effect, ErrorIdentity, Headers, Outcome, Reply, Request, Ticks};
pub use upload::Transport;

const MAX_EFFECTS: usize = 2_000;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_TICKS: usize = 100_000;
const MAX_VALUE_NAME_BYTES: usize = 256;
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
    key: [u8; 32],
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

fn random<const N: usize>() -> Option<[u8; N]> {
    let mut buf = [0_u8; N];
    getrandom02::getrandom(&mut buf).ok()?;
    Some(buf)
}

fn is_token(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl EdgeRecorder {
    /// # Errors
    /// `key_hex` is not 64 hex digits.
    pub fn new(key_hex: &str, cloud: &str, api_key: &str, service: &str) -> Result<Self, String> {
        let bytes = hex::decode(key_hex.trim()).map_err(|_| "key: expected 64 hex digits")?;
        let key = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| "key: expected 32 bytes")?;
        let service = Some(service.to_owned()).filter(|s| (1..=64).contains(&s.len()));
        let cloud = cloud.trim_end_matches('/').to_owned();
        Ok(Self { key, cloud, api_key: api_key.to_owned(), service })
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
            found.map(|(_, v)| v.trim().to_owned()).filter(|v| is_token(v))
        };
        let minted = |len: usize| random::<16>().map(|b| hex::encode(b)[..len].to_owned());
        let ids = header("x-reproit-op")
            .or_else(|| minted(16))
            .zip(header("x-reproit-trace").or_else(|| minted(32)));
        let (op_id, trace_id) = ids.unwrap_or_default();
        let request = Request {
            method: method.to_ascii_uppercase(),
            target: target.to_owned(),
            headers: headers.to_vec(),
            body: Body::from_bytes(body),
        };
        // `as` saturates a negative or NaN clock to 0.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let started_ms = now_ms as u64;
        let overflow = op_id.is_empty() || body.len() > MAX_BODY_BYTES;
        EdgeOp {
            recorder: self.clone(),
            op_id,
            trace_id,
            parent: header("x-reproit-parent"),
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
    op_id: String,
    trace_id: String,
    parent: Option<String>,
    started_ms: u64,
    request: Request,
    effects: Vec<Effect>,
    ticks: Ticks,
    reason: Option<String>,
    overflow: bool,
}

impl EdgeOp {
    /// The op ID, for the `x-reproit-op` header of outbound calls to other Repro It services.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.op_id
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
        let bits = u64::from_le_bytes(random::<8>().unwrap_or_default());
        // The mantissa of a float in [1, 2) gives [0, 1) without a lossy cast.
        let value = f64::from_bits(0x3ff0_0000_0000_0000 | (bits >> 12)) - 1.0;
        self.tick(|t| t.rand.push(value));
        value
    }

    /// A random UUID v4, recorded.
    pub fn uuid(&mut self) -> String {
        let mut b = random::<16>().unwrap_or_default();
        b[6] = (b[6] & 0x0f) | 0x40;
        b[8] = (b[8] & 0x3f) | 0x80;
        let h = hex::encode(b);
        let uuid = format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]);
        self.tick(|t| t.uuid.push(uuid.clone()));
        uuid
    }

    /// Records the claims that an auth check returned (`null` when it failed), never a token.
    pub fn record_auth(&mut self, claims: Value) {
        self.tick(|t| t.auth.push(claims));
    }

    /// Records what the app read from in-memory state under `name`. A name that is empty, over
    /// 256 bytes, or holds a control character is never recorded.
    pub fn record_value(&mut self, name: &str, value: Value) {
        let valid = !name.is_empty()
            && name.len() <= MAX_VALUE_NAME_BYTES
            && !name.chars().any(char::is_control);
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
        let reply =
            Reply::Http { status, headers: clean(resp_headers), body: Body::from_bytes(resp_body) };
        self.effects.push(Effect::http(call, reply));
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
        let failed = status >= 500 || error.is_some() || self.reason.is_some();
        let valid = (100..=599).contains(&status)
            && self.request.target.starts_with('/')
            && !self.request.method.is_empty()
            && self.request.method.bytes().all(|b| b.is_ascii_uppercase());
        if !failed || self.overflow || !valid {
            return None;
        }
        let error =
            error.map(|e| ErrorIdentity { kind: e.kind, message: e.message, frame: e.frame });
        let id = format!("f-{:013}-{:08x}", self.started_ms, u32::from_le_bytes(random()?));
        let mut capture = Capture {
            format: 1,
            id,
            recorded_at_ms: self.started_ms,
            op_id: self.op_id,
            status: "failed",
            request: self.request,
            outcome: Outcome { status, error, capture_reason: self.reason },
            effects: self.effects,
            boot: Vec::new(),
            support: Vec::new(),
            ticks: self.ticks,
            trace_id: self.trace_id,
            parent_op_id: self.parent,
            service: self.recorder.service.clone(),
        };
        redact::redact(&mut capture, random()?);
        let bytes = seal(&self.recorder.key, &serde_json::to_vec(&capture).ok()?)?;
        Some(SealedCapture { metadata: upload::metadata(&capture), id: capture.id, bytes })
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

/// `RPIT1` + a random 24-byte nonce + XChaCha20-Poly1305 ciphertext.
fn seal(key: &[u8; 32], plain: &[u8]) -> Option<Vec<u8>> {
    let nonce = random::<24>()?;
    let aead = XChaCha20Poly1305::new(Key::from_slice(key));
    let sealed = aead.encrypt(XNonce::from_slice(&nonce), plain).ok()?;
    Some([b"RPIT1".as_slice(), &nonce, &sealed].concat())
}
