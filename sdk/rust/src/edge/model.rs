//! The capture JSON (format 1) as the engine reads it, and the HTTP call key.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub type Headers = Vec<(String, String)>;

/// `{"text": ...}` for UTF-8 and `{"b64": ...}` for other bytes.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Body {
    Text(String),
    B64(String),
}

impl Body {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        use base64::Engine as _;
        match std::str::from_utf8(bytes) {
            Ok(text) => Self::Text(text.to_owned()),
            Err(_) => Self::B64(base64::engine::general_purpose::STANDARD.encode(bytes)),
        }
    }

    fn raw(&self) -> Vec<u8> {
        use base64::Engine as _;
        match self {
            Self::Text(text) => text.as_bytes().to_vec(),
            Self::B64(b64) => base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap_or_else(|_| b64.as_bytes().to_vec()),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Headers,
    pub body: Body,
}

#[derive(Clone, Debug, Serialize)]
pub struct ErrorIdentity {
    pub kind: String,
    pub message: String,
    pub frame: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Outcome {
    pub status: u16,
    pub error: Option<ErrorIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Call {
    Http { method: String, url: String, headers: Headers, body: Body },
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Http { status: u16, headers: Headers, body: Body },
}

#[derive(Clone, Debug, Serialize)]
pub struct Effect {
    pub key: String,
    pub call: Call,
    pub reply: Reply,
}

impl Effect {
    pub fn http(call: Call, reply: Reply) -> Self {
        Self { key: call.key(), call, reply }
    }
}

impl Call {
    /// The same key as `reproit_record::Call::key`: `http:<verb>:<12 hex of the identity hash>`.
    /// Headers stay out, because they hold credentials and per-process values.
    pub fn key(&self) -> String {
        let Self::Http { method, url, body, .. } = self;
        let identity = json!([
            "http",
            method.to_ascii_uppercase(),
            sort_query(url),
            hex::encode(Sha256::digest(body.raw()))
        ]);
        let hash = hex::encode(Sha256::digest(identity.to_string().as_bytes()));
        let slug: String = method
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
            .take(24)
            .collect();
        let slug = if slug.is_empty() { "call" } else { &slug };
        format!("http:{slug}:{}", &hash[..12])
    }
}

fn sort_query(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else { return url.to_owned() };
    let mut pairs: Vec<&str> = query.split('&').filter(|p| !p.is_empty()).collect();
    pairs.sort_unstable();
    format!("{base}?{}", pairs.join("&"))
}

#[derive(Default, Serialize)]
pub struct Ticks {
    pub clock: Vec<f64>,
    pub rand: Vec<f64>,
    pub uuid: Vec<String>,
    pub env: BTreeMap<String, Option<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auth: Vec<Value>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, Vec<Value>>,
}

impl Ticks {
    pub fn len(&self) -> usize {
        let values: usize = self.values.values().map(Vec::len).sum();
        self.clock.len() + self.rand.len() + self.uuid.len() + self.auth.len() + values
    }
}

/// A failed request. Field order is the engine's, so the bytes match what the proxy writes.
#[derive(Serialize)]
pub struct Capture {
    pub format: u32,
    pub id: String,
    pub recorded_at_ms: u64,
    pub op_id: String,
    pub status: &'static str,
    pub request: Request,
    pub outcome: Outcome,
    pub effects: Vec<Effect>,
    pub boot: Vec<Effect>,
    pub support: Vec<Effect>,
    pub ticks: Ticks,
    pub trace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_op_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}
