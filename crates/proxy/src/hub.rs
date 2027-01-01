//! The interface between the wire proxies and the engine. A proxy knows bytes and frames. The
//! engine knows operations, captures, and matching. Every proxy talks to the engine only
//! through `Hub`.

use reproit_record::{Answer, Call, Effect, OpId, Protocol, Reply};

/// Where a recorded call goes, decided when the call starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attribution {
    /// The call belongs to this operation.
    Op(OpId),
    /// The app made the call at startup, before its first operation.
    Boot,
    /// Nobody gets the call (unknown tag, ambiguous, or between operations).
    Dropped,
}

/// A reply that replay gives to a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Replayed {
    /// The bytes or response recorded in production.
    Recorded(Reply),
    /// An `--answer` file. The proxy encodes it for the actual call.
    Answer(Answer),
}

pub trait Hub: Send + Sync + 'static {
    /// Record mode. Decide where a call goes. `tag` is the op ID from the `x-reproit-op` header
    /// or the `/*reproit:<op>*/` SQL comment, when the call had one. `protocol` names the proxy,
    /// so that untagged concurrent traffic can be reported per protocol.
    fn attribute(&self, protocol: Protocol, tag: Option<&OpId>) -> Attribution;

    /// Record mode. A call completed. `support` marks calls that any connection may repeat
    /// (Postgres startup, prepare-only round trips without a value, driver session SQL, Redis
    /// connection setup, see `is_session_sql`). Every later capture holds them, so they must not
    /// hold a value of a request. Support calls are never attributed: their `attribution` is
    /// `Dropped` and the engine ignores it.
    fn record(&self, attribution: Attribution, effect: Effect, support: bool);

    /// Record mode. A call from `attribute` never ran: the server skipped it, and replay skips it
    /// too. The capture of its op misses nothing. Each call ends with exactly one `record`,
    /// `release`, `release_unanswered`, or `release_lost`. A hub that waits for open calls at op
    /// end must stop waiting for this one. The default is for hubs that do not count open calls.
    fn release(&self, _attribution: Attribution) {}

    /// Record mode. As `release`, for a call that the app gave up: it cancelled the call or
    /// closed the connection before the whole reply. The capture misses that call. A process
    /// that crashed leaves such calls too, so they do not spoil the capture of a crash.
    fn release_unanswered(&self, attribution: Attribution) {
        self.release(attribution);
    }

    /// Record mode. As `release`, for a call that happened and that the proxy did not record
    /// (too large, cut short, or relayed raw). The capture of its op misses an effect, so it
    /// is not complete. No other op is affected.
    fn release_lost(&self, attribution: Attribution) {
        self.release(attribution);
    }

    /// Record mode. A connection stopped being recorded, or the app sent more over one that
    /// did. Each op in flight can miss a call, so no capture of it is complete.
    fn lost(&self) {}

    /// Record mode. False when `op` has ended, so that its app code no longer runs. The default
    /// is for hubs that do not know, and it stops a proxy from cleaning up after an op.
    fn is_open(&self, _op: &OpId) -> bool {
        true
    }

    /// Replay mode. The reply for a call, or `None` when there is none. On `None` the proxy
    /// sends a protocol error to the app. The engine has already noted any divergence.
    fn replay(&self, call: &Call) -> Option<Replayed>;

    /// Replay mode. As `replay`, for a call that names its operation in `tag`. Only a hub that
    /// serves several captures needs it.
    fn replay_tagged(&self, _tag: Option<&OpId>, call: &Call) -> Option<Replayed> {
        self.replay(call)
    }

    /// Replay mode. True when one app process serves many captures, so that its closed
    /// connections must not keep their ports.
    fn many_connections(&self) -> bool {
        false
    }

    /// Replay mode. A connection opened with other default transaction modes than the server has,
    /// so a `BEGIN` without modes is not equal to one that names the usual ones.
    fn tx_defaults_changed(&self) {}

    /// Replay mode. The app asked a stand-in for a queue server for data with `command`. Nothing
    /// was recorded, so the reply is an error or says that the queue is empty.
    fn queue_read(&self, _command: &str) {}

    /// Replay mode. As `replay`, for a connection setup call that the proxy can answer itself
    /// (Postgres startup, the MySQL greeting, MongoDB `hello`, Redis setup), so a miss is no
    /// divergence. An authored capture has no recorded setup calls.
    fn replay_setup(&self, call: &Call) -> Option<Replayed> {
        self.replay(call)
    }
}
