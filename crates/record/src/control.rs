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
    /// engine knows the operation before any of its calls reach a proxy. `no_wait` is true when
    /// the shim did not wait, which the engine must allow first, and false when the shim has seen
    /// that the engine took this back, so that it waits for each start from now on.
    Start {
        op: OpId,
        req: HttpRequest,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        no_wait: Option<bool>,
        #[serde(default, flatten)]
        link: TraceLink,
    },
    /// An inbound request or job started that the shim cannot record. It opens an op like `start`,
    /// so that its calls never go to another op, but the op writes no capture. An engine that does
    /// not know this frame answers with an error, and the shim then runs without Repro It.
    Skip { op: OpId, target: String, reason: SkipReason },
    /// The inbound request ended. In record mode `ticks` holds every value the operation read.
    End {
        op: OpId,
        outcome: Outcome,
        #[serde(default)]
        ticks: Ticks,
    },
}

/// Why a shim sent `skip` and not `start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The body is over the capture limit, or its frame is over the line limit.
    TooLarge,
    /// The shim could not read or encode the whole body.
    Unreadable,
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
    /// `no_wait` allows the shim to run the next handlers without this reply.
    Ok {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        capture_response: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_wait: bool,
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
    pub const OK: Self = Self::Ok { capture_response: false, no_wait: false };
}

/// Where an op sits in a trace: the trace ID and the op of the calling service.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceLink {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<OpId>,
}
