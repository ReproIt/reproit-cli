//! The replay socket between the CLI and the app.
//!
//! The CLI listens on a Unix domain socket. The SDK in the app connects
//! twice: an effects channel, where it asks for the recorded result of each
//! hooked call, and a control channel, where the CLI tells it which recorded
//! operation to run and the SDK answers with the outcome. The SDK dispatches
//! each operation to the app in-process, so the app needs no port.
//!
//! A frame is a 4-byte big-endian length, then canonical JSON. A frame is at
//! most `FRAME_BYTES`.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use reproit_record::encode::to_canonical;
use reproit_record::limits::{FRAME_BYTES, SEEDED_ROWS};
use reproit_record::{Call, EffectKind, Input, Operation, OperationId, Outcome};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
pub use uds_windows::{UnixListener, UnixStream};

use crate::matcher::Matcher;

/// The environment the CLI passes to the app.
pub const ENV_MODE: &str = "REPROIT_MODE";
pub const ENV_SOCKET: &str = "REPROIT_REPLAY_SOCKET";
pub const ENV_TOKEN: &str = "REPROIT_REPLAY_TOKEN";
/// Seeded replay: the directory that holds the Postgres socket
/// (`.s.PGSQL.5432`), the database name, and the Redis socket path. With
/// them set, the SDK runs database and cache calls live against these servers
/// (user `reproit`, no password) and reports each one as `SdkMessage::Seeded`.
pub const ENV_SEEDED_POSTGRES: &str = "REPROIT_SEEDED_POSTGRES";
pub const ENV_SEEDED_DATABASE: &str = "REPROIT_SEEDED_DATABASE";
pub const ENV_SEEDED_REDIS: &str = "REPROIT_SEEDED_REDIS";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Effects,
    Control,
}

/// Messages from the SDK to the CLI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SdkMessage {
    Hello {
        token: String,
        sdk: String,
        version: String,
        channel: Channel,
    },
    Effect {
        id: u64,
        operation_id: OperationId,
        seq: u32,
        call_key: String,
        call: Call,
    },
    /// Seeded replay: asks to run the next database or cache call of the
    /// operation. The CLI answers `go` in the recorded order.
    Turn { operation_id: OperationId },
    /// Seeded replay: a database or cache call that ran live, and its result
    /// in the record format (a database result with `origins`). No reply.
    Seeded {
        operation_id: OperationId,
        seq: u32,
        call: Call,
        result: Value,
    },
    Outcome {
        operation_id: OperationId,
        outcome: Outcome,
        /// False when no route or job handler took the input.
        handled: bool,
        /// The peak memory of the app process when the operation ended. Replay
        /// of an out-of-memory crash compares it with the recorded limit.
        #[serde(default)]
        peak_memory_bytes: Option<u64>,
    },
}

/// Messages from the CLI to the SDK.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CliMessage {
    /// `seq` is the recorded position of the effect. Virtual timers use it.
    Result {
        id: u64,
        seq: u32,
        result: Value,
    },
    Diverged {
        id: u64,
        reason: String,
    },
    Run {
        operation: RunOperation,
    },
    Shutdown,
    Go,
}

/// The part of a recorded operation that the SDK needs to run it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunOperation {
    pub id: OperationId,
    pub name: String,
    pub parent: Option<OperationId>,
    pub input: Input,
}

#[derive(Clone, Debug)]
pub struct Ran {
    pub outcome: Outcome,
    pub handled: bool,
    pub peak_memory_bytes: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("replay socket: {0}")]
    Io(#[from] io::Error),
    #[error("replay frame of {0} bytes is above the limit")]
    FrameTooLarge(usize),
    #[error("replay message is not valid: {0}")]
    Message(String),
    #[error("the app did not connect to the replay socket within {0:?}")]
    NoConnection(Duration),
    #[error("the app closed the replay connection")]
    Closed,
}

pub fn write_frame<T: Serialize>(stream: &mut impl Write, message: &T) -> Result<(), ServeError> {
    let text = to_canonical(message).map_err(|error| ServeError::Message(error.to_string()))?;
    if text.len() > FRAME_BYTES {
        return Err(ServeError::FrameTooLarge(text.len()));
    }
    let length = u32::try_from(text.len()).map_err(|_| ServeError::FrameTooLarge(text.len()))?;
    let mut frame = Vec::with_capacity(4 + text.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(text.as_bytes());
    stream.write_all(&frame)?;
    Ok(stream.flush()?)
}

/// Reads one frame. `Ok(None)` means the peer closed the connection.
pub fn read_frame<T: DeserializeOwned>(stream: &mut impl Read) -> Result<Option<T>, ServeError> {
    let mut header = [0_u8; 4];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let length = u32::from_be_bytes(header) as usize;
    if length > FRAME_BYTES {
        return Err(ServeError::FrameTooLarge(length));
    }
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| ServeError::Message(error.to_string()))
}

/// The CLI side: serves effects from a matcher and drives operations.
pub struct ReplayServer {
    shared: Arc<Shared>,
    controls: Receiver<UnixStream>,
}

struct Shared {
    token: String,
    matcher: Mutex<Matcher>,
    divergences: Mutex<Divergences>,
    seeded: Mutex<SeededCalls>,
    order: Mutex<Order>,
    turned: Condvar,
}

/// How long a live call waits for its turn. A fix can change how many calls
/// an operation makes, so a turn that never comes must not stop the replay.
pub const TURN_WAIT: Duration = Duration::from_secs(2);

/// Seeded replay: the recorded order of the database and cache calls of the
/// operations that replay drives. A live call waits until the calls recorded
/// before it in other operations are done, so a race happens again the way
/// it happened in production (decision 104).
#[derive(Default)]
struct Order {
    /// Each call as (operation, its position among the operation's state
    /// calls), in recorded completion order.
    calls: Vec<(OperationId, usize)>,
    position: HashMap<(OperationId, usize), usize>,
    /// Turns each operation asked for. Asking for call `k` means that call
    /// `k - 1` is done.
    asked: HashMap<OperationId, usize>,
    finished: HashSet<OperationId>,
}

impl Order {
    fn done(&self, operation: &OperationId, index: usize) -> bool {
        self.finished.contains(operation)
            || self
                .asked
                .get(operation)
                .is_some_and(|asked| *asked >= index + 2)
    }

    fn may_run(&self, operation: &OperationId, index: usize) -> bool {
        let Some(&at) = self.position.get(&(operation.clone(), index)) else {
            return true;
        };
        let earlier = self.calls[..at]
            .iter()
            .filter(|(other, _)| other != operation);
        earlier.into_iter().all(|(other, j)| self.done(other, *j))
    }
}

/// True for a database or cache call that a seeded replay runs live and in
/// order. A connect is driver work.
pub fn is_ordered_state_call(call: &Call) -> bool {
    match call {
        Call::Database { sql, .. } => sql != "CONNECT",
        Call::Cache { command, .. } => command != "CONNECT",
        _ => false,
    }
}

/// The live calls of a seeded replay, in arrival order. At most
/// `SEEDED_ROWS` are kept: a replay that makes more is incomplete.
#[derive(Clone, Debug, Default)]
pub struct SeededCalls {
    pub calls: Vec<SeededCall>,
    pub overflow: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SeededCall {
    pub operation_id: OperationId,
    pub seq: u32,
    pub call: Call,
    pub result: Value,
}

/// The calls that had no recording, in order. Only the first few reasons are
/// kept, because an app that catches the error can make many more calls.
#[derive(Default)]
struct Divergences {
    count: usize,
    reasons: Vec<String>,
    /// A call to the database or the cache had no recording: seeded replay
    /// can still prove the fix.
    at_state: bool,
}

const KEPT_DIVERGENCES: usize = 16;

impl ReplayServer {
    pub fn bind(path: &Path, token: String, matcher: Matcher) -> Result<ReplayServer, ServeError> {
        let listener = UnixListener::bind(path)?;
        let shared = Arc::new(Shared {
            token,
            matcher: Mutex::new(matcher),
            divergences: Mutex::new(Divergences::default()),
            seeded: Mutex::new(SeededCalls::default()),
            order: Mutex::new(Order::default()),
            turned: Condvar::new(),
        });
        let (sender, controls) = channel();
        let accept_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("reproit-replay-accept".into())
            .spawn(move || accept_loop(&listener, &accept_shared, &sender))?;
        Ok(ReplayServer { shared, controls })
    }

    /// Waits until the app finished startup and opened its control channel.
    pub fn accept_control(&self, timeout: Duration) -> Result<ControlChannel, ServeError> {
        let stream = self
            .controls
            .recv_timeout(timeout)
            .map_err(|_| ServeError::NoConnection(timeout))?;
        Ok(ControlChannel { stream })
    }

    /// The first call that had no recording, if any.
    pub fn divergence(&self) -> Option<String> {
        self.divergence_since(0)
    }

    /// How many calls had no recording so far.
    pub fn divergence_count(&self) -> usize {
        self.shared.divergences.lock().map_or(0, |d| d.count)
    }

    /// Seeded replay: from now on, live state calls of `operations` run in
    /// their recorded order. A capture without call times keeps no order.
    pub fn keep_order(&self, operations: &[&Operation]) {
        let mut calls = Vec::new();
        for operation in operations {
            let state = operation
                .effects
                .iter()
                .filter(|e| is_ordered_state_call(&e.call));
            for (index, effect) in state.enumerate() {
                let Some(at) = effect.at_us else { return };
                calls.push((at, operation.id.clone(), index));
            }
        }
        calls.sort_by_key(|(at, ..)| *at);
        if let Ok(mut order) = self.shared.order.lock() {
            order.calls = calls
                .into_iter()
                .map(|(_, id, index)| (id, index))
                .collect();
            let positions = order
                .calls
                .iter()
                .enumerate()
                .map(|(at, key)| (key.clone(), at));
            order.position = positions.collect();
        }
    }

    /// Seeded replay: an operation ended, so its turns are all done.
    pub fn finished(&self, operation: &OperationId) {
        if let Ok(mut order) = self.shared.order.lock() {
            order.finished.insert(operation.clone());
        }
        self.shared.turned.notify_all();
    }

    /// True when a database or cache call had no recording.
    pub fn diverged_at_state(&self) -> bool {
        self.shared.divergences.lock().is_ok_and(|d| d.at_state)
    }

    /// The live calls of a seeded replay so far.
    pub fn seeded_calls(&self) -> SeededCalls {
        self.shared
            .seeded
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// The first call without a recording after the first `count` ones.
    pub fn divergence_since(&self, count: usize) -> Option<String> {
        let divergences = self.shared.divergences.lock().ok()?;
        if divergences.count <= count {
            return None;
        }
        let kept = divergences
            .reasons
            .get(count)
            .or(divergences.reasons.last());
        Some(
            kept.cloned()
                .unwrap_or_else(|| "a call had no recording".into()),
        )
    }
}

fn accept_loop(listener: &UnixListener, shared: &Arc<Shared>, controls: &Sender<UnixStream>) {
    for mut stream in listener.incoming().filter_map(Result::ok) {
        let channel = match read_frame::<SdkMessage>(&mut stream) {
            Ok(Some(SdkMessage::Hello { token, channel, .. })) if token == shared.token => channel,
            _ => continue,
        };
        let running = match channel {
            Channel::Control => controls.send(stream).is_ok(),
            Channel::Effects => {
                let shared = Arc::clone(shared);
                std::thread::Builder::new()
                    .name("reproit-replay-effects".into())
                    .spawn(move || serve_effects(stream, &shared))
                    .is_ok()
            }
        };
        if !running {
            return;
        }
    }
}

fn serve_effects(mut stream: UnixStream, shared: &Shared) {
    loop {
        let (id, operation_id, call) = match read_frame::<SdkMessage>(&mut stream) {
            Ok(Some(SdkMessage::Effect {
                id,
                operation_id,
                call,
                ..
            })) => (id, operation_id, call),
            Ok(Some(SdkMessage::Turn { operation_id })) => {
                wait_for_turn(shared, &operation_id);
                if write_frame(&mut stream, &CliMessage::Go).is_err() {
                    return;
                }
                continue;
            }
            Ok(Some(SdkMessage::Seeded {
                operation_id,
                seq,
                call,
                result,
            })) => {
                if let Ok(mut seeded) = shared.seeded.lock() {
                    if seeded.calls.len() < SEEDED_ROWS {
                        let call = SeededCall {
                            operation_id,
                            seq,
                            call,
                            result,
                        };
                        seeded.calls.push(call);
                    } else {
                        seeded.overflow = true;
                    }
                }
                continue;
            }
            _ => return,
        };
        let at_state = matches!(call.kind(), EffectKind::Database | EffectKind::Cache);
        let answer = match shared.matcher.lock() {
            Ok(mut matcher) => matcher.answer(&operation_id, &call),
            Err(_) => Err("replay matcher failed".to_owned()),
        };
        let reply = match answer {
            Ok((seq, result)) => CliMessage::Result { id, seq, result },
            Err(reason) => {
                if let Ok(mut divergences) = shared.divergences.lock() {
                    divergences.count += 1;
                    divergences.at_state |= at_state;
                    if divergences.reasons.len() < KEPT_DIVERGENCES {
                        divergences.reasons.push(reason.clone());
                    }
                }
                CliMessage::Diverged { id, reason }
            }
        };
        if write_frame(&mut stream, &reply).is_err() {
            return;
        }
    }
}

fn wait_for_turn(shared: &Shared, operation: &OperationId) {
    let Ok(mut order) = shared.order.lock() else {
        return;
    };
    let index = order.asked.get(operation).copied().unwrap_or(0);
    order.asked.insert(operation.clone(), index + 1);
    shared.turned.notify_all();
    let deadline = std::time::Instant::now() + TURN_WAIT;
    while !order.may_run(operation, index) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return;
        }
        order = match shared.turned.wait_timeout(order, left) {
            Ok((order, _)) => order,
            Err(_) => return,
        };
    }
}

/// The CLI end of the control channel.
pub struct ControlChannel {
    stream: UnixStream,
}

impl ControlChannel {
    /// Runs one recorded operation and waits for its outcome and whether a
    /// handler took it.
    pub fn run(&mut self, operation: &Operation, timeout: Duration) -> Result<Ran, ServeError> {
        self.start(operation)?;
        loop {
            let (id, ran) = self.next_outcome(timeout)?;
            if id == operation.id {
                return Ok(ran);
            }
        }
    }

    /// Starts one recorded operation without waiting. The SDK runs started
    /// operations at the same time, so seeded replay can repeat a race.
    pub fn start(&mut self, operation: &Operation) -> Result<(), ServeError> {
        let run = CliMessage::Run {
            operation: RunOperation {
                id: operation.id.clone(),
                name: operation.name.clone(),
                parent: operation.parent.clone(),
                input: operation.input.clone(),
            },
        };
        write_frame(&mut self.stream, &run)
    }

    /// The next outcome of a started operation, in the order they finish.
    pub fn next_outcome(&mut self, timeout: Duration) -> Result<(OperationId, Ran), ServeError> {
        self.stream.set_read_timeout(Some(timeout))?;
        loop {
            match read_frame::<SdkMessage>(&mut self.stream)? {
                Some(SdkMessage::Outcome {
                    operation_id,
                    outcome,
                    handled,
                    peak_memory_bytes,
                }) => {
                    let ran = Ran {
                        outcome,
                        handled,
                        peak_memory_bytes,
                    };
                    return Ok((operation_id, ran));
                }
                Some(_) => {}
                None => return Err(ServeError::Closed),
            }
        }
    }

    pub fn shutdown(mut self) {
        let _ = write_frame(&mut self.stream, &CliMessage::Shutdown);
    }
}

/// Why a replayed call got no result.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("diverged: {0}")]
    Diverged(String),
    #[error("{0}")]
    Serve(#[from] ServeError),
}

/// The SDK side of the effects channel.
pub struct ReplayClient {
    stream: Mutex<UnixStream>,
    next_id: AtomicU64,
    /// Where and how to connect again, for `turn`.
    hello: (PathBuf, String, String, String),
}

impl ReplayClient {
    pub fn connect(
        path: &Path,
        token: &str,
        sdk: &str,
        version: &str,
    ) -> Result<ReplayClient, ServeError> {
        let stream = connect(path, token, sdk, version, Channel::Effects)?;
        let hello = (path.to_owned(), token.into(), sdk.into(), version.into());
        Ok(ReplayClient {
            stream: Mutex::new(stream),
            next_id: AtomicU64::new(0),
            hello,
        })
    }

    /// Seeded replay: waits until the next database or cache call of
    /// `operation` may run. It blocks, so it uses its own connection, and
    /// other operations go on meanwhile.
    pub fn turn(&self, operation: &OperationId) -> Result<(), ServeError> {
        let (path, token, sdk, version) = &self.hello;
        let mut stream = connect(path, token, sdk, version, Channel::Effects)?;
        let ask = SdkMessage::Turn {
            operation_id: operation.clone(),
        };
        write_frame(&mut stream, &ask)?;
        match read_frame::<CliMessage>(&mut stream)? {
            Some(CliMessage::Go) => Ok(()),
            Some(other) => Err(ServeError::Message(format!("unexpected reply {other:?}"))),
            None => Err(ServeError::Closed),
        }
    }

    /// Seeded replay: reports a database or cache call that ran live.
    pub fn seeded(
        &self,
        operation: &OperationId,
        seq: u32,
        call: &Call,
        result: &Value,
    ) -> Result<(), ServeError> {
        let message = SdkMessage::Seeded {
            operation_id: operation.clone(),
            seq,
            call: call.clone(),
            result: result.clone(),
        };
        let mut stream = self
            .stream
            .lock()
            .map_err(|_| ServeError::Message("replay client lock poisoned".into()))?;
        write_frame(&mut *stream, &message)
    }

    /// The recorded result of `call` and its recorded position.
    pub fn effect(
        &self,
        operation: &OperationId,
        seq: u32,
        call: &Call,
    ) -> Result<(u32, Value), ReplayError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = SdkMessage::Effect {
            id,
            operation_id: operation.clone(),
            seq,
            call_key: call.key(),
            call: call.clone(),
        };
        let mut stream = self
            .stream
            .lock()
            .map_err(|_| ServeError::Message("replay client lock poisoned".into()))?;
        write_frame(&mut *stream, &message)?;
        match read_frame::<CliMessage>(&mut *stream)? {
            Some(CliMessage::Result {
                id: got,
                seq,
                result,
            }) if got == id => Ok((seq, result)),
            Some(CliMessage::Diverged { reason, .. }) => Err(ReplayError::Diverged(reason)),
            Some(other) => Err(ServeError::Message(format!("unexpected reply {other:?}")).into()),
            None => Err(ServeError::Closed.into()),
        }
    }
}

/// The SDK side of the control channel.
pub struct ControlClient {
    stream: UnixStream,
}

impl ControlClient {
    pub fn connect(
        path: &Path,
        token: &str,
        sdk: &str,
        version: &str,
    ) -> Result<ControlClient, ServeError> {
        Ok(ControlClient {
            stream: connect(path, token, sdk, version, Channel::Control)?,
        })
    }

    /// A second handle on the same channel, so the SDK can send outcomes
    /// while a thread waits for the next operation.
    pub fn try_clone(&self) -> Result<ControlClient, ServeError> {
        let stream = self.stream.try_clone()?;
        Ok(ControlClient { stream })
    }

    /// The next operation to run, or `None` when the CLI is done.
    pub fn next_operation(&mut self) -> Result<Option<RunOperation>, ServeError> {
        match read_frame::<CliMessage>(&mut self.stream)? {
            Some(CliMessage::Run { operation }) => Ok(Some(operation)),
            Some(CliMessage::Shutdown) | None => Ok(None),
            Some(other) => Err(ServeError::Message(format!("unexpected control {other:?}"))),
        }
    }

    pub fn send_outcome(
        &mut self,
        operation_id: OperationId,
        outcome: Outcome,
        handled: bool,
    ) -> Result<(), ServeError> {
        let message = SdkMessage::Outcome {
            operation_id,
            outcome,
            handled,
            peak_memory_bytes: crate::memory::peak_bytes(),
        };
        write_frame(&mut self.stream, &message)
    }
}

fn connect(
    path: &Path,
    token: &str,
    sdk: &str,
    version: &str,
    channel: Channel,
) -> Result<UnixStream, ServeError> {
    let mut stream = UnixStream::connect(path)?;
    let hello = SdkMessage::Hello {
        token: token.to_owned(),
        sdk: sdk.to_owned(),
        version: version.to_owned(),
        channel,
    };
    write_frame(&mut stream, &hello)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use reproit_record::Body;
    use serde_json::json;

    use super::*;
    use crate::test_support::{capture_with, http_input};

    #[test]
    fn frame_limit_holds_at_and_above_boundary() {
        let mut buffer = Vec::new();
        let at_limit = "a".repeat(FRAME_BYTES - 2);
        write_frame(&mut buffer, &at_limit).unwrap();
        let back: Option<String> = read_frame(&mut buffer.as_slice()).unwrap();
        assert_eq!(back.unwrap().len(), FRAME_BYTES - 2);
        let above = "a".repeat(FRAME_BYTES - 1);
        assert!(matches!(
            write_frame(&mut Vec::new(), &above),
            Err(ServeError::FrameTooLarge(_))
        ));
        let mut oversized = u32::try_from(FRAME_BYTES + 1)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        oversized.extend_from_slice(b"{}");
        assert!(matches!(
            read_frame::<Value>(&mut oversized.as_slice()),
            Err(ServeError::FrameTooLarge(_))
        ));
    }

    #[test]
    fn effect_message_round_trips() {
        let message = SdkMessage::Effect {
            id: 1,
            operation_id: OperationId::startup(),
            seq: 0,
            call_key: "k".into(),
            call: Call::Env {
                name: "PORT".into(),
            },
        };
        let mut buffer = Vec::new();
        write_frame(&mut buffer, &message).unwrap();
        assert_eq!(
            read_frame::<SdkMessage>(&mut buffer.as_slice()).unwrap(),
            Some(message)
        );
    }

    #[test]
    fn server_serves_effects_and_runs_operations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.sock");
        let effect = reproit_record::Effect::new(
            0,
            Call::Env {
                name: "PORT".into(),
            },
            json!({"value": "x"}),
        );
        let capture = capture_with(
            http_input("GET", "/", Value::Null),
            vec![effect],
            Value::Null,
        );
        let server = ReplayServer::bind(&path, "t".into(), Matcher::new(&capture)).unwrap();
        let target = capture.target.clone();
        let app = std::thread::spawn(move || {
            let client = ReplayClient::connect(&path, "t", "test", "0").unwrap();
            let mut control = ControlClient::connect(&path, "t", "test", "0").unwrap();
            let run = control.next_operation().unwrap().unwrap();
            let (_, result) = client
                .effect(
                    &run.id,
                    0,
                    &Call::Env {
                        name: "PORT".into(),
                    },
                )
                .unwrap();
            assert_eq!(result["value"], "x");
            let missing = client.effect(
                &run.id,
                1,
                &Call::Database {
                    sql: "SELECT 1".into(),
                    params: vec![],
                },
            );
            assert!(matches!(missing, Err(ReplayError::Diverged(_))));
            control
                .send_outcome(run.id, Outcome::new(204, vec![], Body::Empty, None), true)
                .unwrap();
            assert!(control.next_operation().unwrap().is_none());
        });
        let mut control = server.accept_control(Duration::from_secs(5)).unwrap();
        let ran = control.run(&target, Duration::from_secs(5)).unwrap();
        assert_eq!(ran.outcome.status, 204);
        assert!(ran.peak_memory_bytes.is_some());
        control.shutdown();
        app.join().unwrap();
        assert!(server.divergence().unwrap().contains("database SELECT 1"));
        assert!(server.diverged_at_state());
    }

    /// A and B read, then write, as in a recorded race: A read (1), B read
    /// (2), A write (3), B write (4). B's read must wait for A's read, and
    /// A's write for B's read.
    #[test]
    fn live_state_calls_keep_their_recorded_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.sock");
        let call = Call::Database {
            sql: "SELECT 1".into(),
            params: vec![],
        };
        let operation = |id: &str, times: &[u64]| {
            let mut capture =
                capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
            capture.target.id = OperationId::try_from(id.to_owned()).unwrap();
            for (seq, &at) in times.iter().enumerate() {
                let mut effect = reproit_record::Effect::new(
                    u32::try_from(seq).unwrap(),
                    call.clone(),
                    json!({"ok": 1}),
                );
                effect.at_us = Some(at);
                capture.target.effects.push(effect);
            }
            capture.target
        };
        let (a, b, c) = (
            operation("ha", &[1, 3]),
            operation("hb", &[2, 4]),
            operation("hc", &[5]),
        );
        let capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let server = ReplayServer::bind(&path, "t".into(), Matcher::new(&capture)).unwrap();
        server.keep_order(&[&a, &b, &c]);
        let client = Arc::new(ReplayClient::connect(&path, "t", "test", "0").unwrap());
        let (sent, events) = channel();
        let run = |id: OperationId, turns: usize| {
            let (client, sent) = (Arc::clone(&client), sent.clone());
            std::thread::spawn(move || {
                for turn in 0..turns {
                    client.turn(&id).unwrap();
                    sent.send(format!("{id}{turn}")).unwrap();
                }
            })
        };
        let second = run(b.id.clone(), 1);
        std::thread::sleep(Duration::from_millis(100));
        assert!(events.try_recv().is_err(), "B's read waits for A's read");
        let first = run(a.id.clone(), 2);
        first.join().unwrap();
        second.join().unwrap();
        let order: Vec<String> = events.try_iter().collect();
        assert_eq!(order.iter().position(|e| e == "hb0"), Some(1), "{order:?}");
        // Once A ends, B's write comes at once.
        server.finished(&a.id);
        let started = std::time::Instant::now();
        client.turn(&b.id).unwrap();
        assert!(started.elapsed() < TURN_WAIT);
        // B's write is not known to be done (B neither asks again nor ends),
        // so C waits, but only up to the limit.
        let started = std::time::Instant::now();
        client.turn(&c.id).unwrap();
        assert!(started.elapsed() >= TURN_WAIT);
    }

    #[test]
    fn seeded_calls_are_kept_up_to_their_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.sock");
        let capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let server = ReplayServer::bind(&path, "t".into(), Matcher::new(&capture)).unwrap();
        let client = ReplayClient::connect(&path, "t", "test", "0").unwrap();
        let call = Call::Database {
            sql: "SELECT 1".into(),
            params: vec![],
        };
        let operation = OperationId::startup();
        let send = |count: usize| {
            for seq in 0..count {
                let seq = u32::try_from(seq).unwrap();
                client
                    .seeded(&operation, seq, &call, &json!({"rows": []}))
                    .unwrap();
            }
            // An effect round trip: every seeded message before it has arrived.
            let env = Call::Env { name: "X".into() };
            let _ = client.effect(&operation, 0, &env);
        };
        send(SEEDED_ROWS);
        let kept = server.seeded_calls();
        assert_eq!((kept.calls.len(), kept.overflow), (SEEDED_ROWS, false));
        assert_eq!(kept.calls[1].seq, 1);
        assert!(!server.diverged_at_state(), "an env call is not state");
        send(1);
        let kept = server.seeded_calls();
        assert_eq!((kept.calls.len(), kept.overflow), (SEEDED_ROWS, true));
    }
}
