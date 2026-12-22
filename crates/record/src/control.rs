//! The control protocol between a shim and the engine: one JSON object per line over a loopback
//! TCP connection. Every shim frame has an `id`, and the engine answers each frame with a frame
//! that carries the same `id`. See `docs/protocol.md`.

use serde::{Deserialize, Serialize};

use crate::{Body, HttpRequest, OpId, Outcome, Ticks, TraceId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Record,
    Replay,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShimFrame {
    pub id: u64,
    #[serde(flatten)]
    pub msg: ShimMsg,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ShimMsg {
    /// The first frame on a connection.
    Hello { sdk: String, version: String },
    /// An inbound request started. The shim waits for the reply before the handler runs, so the
    /// engine knows the operation before any of its calls reach a proxy.
    Start {
        op: OpId,
        req: HttpRequest,
        #[serde(default, flatten)]
        link: TraceLink,
    },
    /// The inbound request ended. In record mode `ticks` holds every value the operation read.
    End {
        op: OpId,
        outcome: Outcome,
        #[serde(default)]
        ticks: Ticks,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EngineFrame {
    pub id: u64,
    #[serde(flatten)]
    pub msg: EngineMsg,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum EngineMsg {
    /// The reply to `hello`.
    Hello { mode: Mode },
    /// The reply to `start` and `end` in record mode, and to `end` in replay mode. On `start`,
    /// `capture_response` asks the shim to send the response status, headers, and body in `end`.
    Ok {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        capture_response: bool,
    },
    /// The reply to `start` in replay mode: the values the operation read in production.
    Ticks {
        ticks: Ticks,
        /// The recorded payload of a job capture, which `runOp` gives to the job in replay.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<Body>,
        /// The recorded metadata of a job capture, in order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        metadata: Vec<(String, String)>,
    },
    /// The engine refused the frame. A shim in record mode goes on without Repro It.
    Error { message: String },
}

impl EngineMsg {
    /// The plain `ok` reply.
    pub const OK: Self = Self::Ok { capture_response: false };
}

/// Where an op sits in a trace: the trace ID and the op of the calling service.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceLink {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<OpId>,
}
