//! The replay socket between the CLI and the app. The SDK connects twice: an effects
//! channel, where it asks for the recorded result of each hooked call, and a control
//! channel, where the CLI names the operation to run and the SDK answers with its
//! outcome. A frame is a 4-byte big-endian length, then canonical JSON (`FRAME_BYTES`).

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use reproit_record::encode::to_canonical;
use reproit_record::limits::{
    CHILD_OPERATIONS, FRAME_BYTES, PADDED_BODY_BYTES, PREFIX_OPERATIONS, SEEDED_ROWS,
};
use reproit_record::{Body, Call, Input, Operation, OperationId, Outcome};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
pub use uds_windows::{UnixListener, UnixStream};

use crate::bridge::{Fault, Store};
use crate::compare::ReplayEnd;
use crate::matcher::Matcher;
use crate::seed::Unread;

pub const ENV_MODE: &str = "REPROIT_MODE";
pub const ENV_SOCKET: &str = "REPROIT_REPLAY_SOCKET";
pub const ENV_TOKEN: &str = "REPROIT_REPLAY_TOKEN";
/// Seeded replay: the stores that run, as a comma list (`bridge::Store`), and
/// the database name. With them set, the SDK runs database and cache calls
/// live through the bridges and reports each as `SdkMessage::Seeded`.
pub const ENV_SEEDED_STORES: &str = "REPROIT_SEEDED_STORES";
pub const ENV_SEEDED_DATABASE: &str = "REPROIT_SEEDED_DATABASE";
/// Seeded replay: the file of the stand-in of each mask in a typed column,
/// as one JSON object (decision 325). The CLI writes it after the seed.
pub const ENV_SEEDED_STAND_INS: &str = "REPROIT_SEEDED_STAND_INS";
/// The largest stand-in file that the SDK reads.
const STAND_INS_MAX_BYTES: u64 = 16 * 1024 * 1024;
static STAND_INS: OnceLock<HashMap<String, String>> = OnceLock::new();

/// The stand-in that the SDK binds in place of a masked SQL parameter in seeded replay,
/// so a typed column and a cast such as `$1::uuid` take it. The file appears after the
/// seed: a read before it finds nothing, and the first read after it keeps the file. A
/// file that is not valid keeps no stand-in and says so once: the query fails as with the mask.
pub fn seeded_stand_in(text: &str) -> Option<String> {
    crate::redact::is_masked(text).then_some(())?;
    if STAND_INS.get().is_none() {
        let path = std::env::var_os(ENV_SEEDED_STAND_INS)?;
        let table = read_stand_ins(Path::new(&path)).unwrap_or_else(|error| {
            eprintln!("reproit: {ENV_SEEDED_STAND_INS} is not valid: {error}");
            Some(HashMap::new())
        });
        drop(STAND_INS.set(table?));
    }
    STAND_INS.get()?.get(text).cloned()
}

/// The stand-in file at `path`, or `None` when it is not there yet.
pub fn read_stand_ins(path: &Path) -> Result<Option<HashMap<String, String>>, String> {
    let mut bytes = Vec::new();
    let file = std::fs::File::open(path);
    match file.and_then(|file| file.take(STAND_INS_MAX_BYTES + 1).read_to_end(&mut bytes)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        read => read.map_err(|e| e.to_string())?,
    };
    if bytes.len() as u64 > STAND_INS_MAX_BYTES {
        return Err(format!("it has more than {STAND_INS_MAX_BYTES} bytes"));
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Effects,
    Control,
    /// After the hello, the bytes of the store's own protocol (decision 338).
    Seeded,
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
        /// The store of a seeded stream, and only of one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store: Option<Store>,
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
    Turn {
        operation_id: OperationId,
    },
    /// Seeded replay: a call that ran live. No reply.
    Seeded(SeededCall),
    Outcome(Ran),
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
    /// The SDK sends the body with spaces up to this length (`padded_length`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_bytes: Option<u64>,
}

/// The declared length of a request body that a mask or a JSON value made shorter, so
/// that a size limit of the app acts as it did. Spaces change no JSON value, and a
/// body that is one mask holds nothing else (decision 434).
pub fn padded_length(input: &Input) -> Option<u64> {
    let Input::Http { headers, body, .. } = input else {
        return None;
    };
    let opaque = matches!(body, Body::Json { .. })
        || matches!(body, Body::Text { text } if crate::redact::is_masked(text));
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    let declared = length?.1.trim().parse::<u64>().ok()?;
    let shorter = declared > body.to_bytes()?.len() as u64;
    (opaque && shorter && declared <= PADDED_BODY_BYTES).then_some(declared)
}

/// How an operation ended in the app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ran {
    pub operation_id: OperationId,
    pub outcome: Outcome,
    /// False when no route or job handler took the input.
    pub handled: bool,
    /// Replay of an out-of-memory crash compares it with the recorded limit.
    #[serde(default)]
    pub peak_memory_bytes: Option<u64>,
}

/// Seeded replay: a database or cache call that ran live, and its result in
/// the record format (a database result with `origins`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeededCall {
    pub operation_id: OperationId,
    pub seq: u32,
    pub call: Call,
    pub result: Value,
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
    let len = text.len();
    let length = u32::try_from(len).ok().filter(|_| len <= FRAME_BYTES);
    let length = length.ok_or(ServeError::FrameTooLarge(len))?;
    stream.write_all(&[&length.to_be_bytes()[..], text.as_bytes()].concat())?;
    Ok(stream.flush()?)
}

/// Reads one frame. `Ok(None)` means the peer closed the connection.
pub fn read_frame<T: DeserializeOwned>(stream: &mut impl Read) -> Result<Option<T>, ServeError> {
    let mut header = [0_u8; 4];
    if let Err(error) = stream.read_exact(&mut header) {
        let closed = error.kind() == io::ErrorKind::UnexpectedEof;
        return if closed { Ok(None) } else { Err(error.into()) };
    }
    let length = u32::from_be_bytes(header) as usize;
    if length > FRAME_BYTES {
        return Err(ServeError::FrameTooLarge(length));
    }
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body)?;
    let message = serde_json::from_slice(&body).map_err(|e| ServeError::Message(e.to_string()))?;
    Ok(Some(message))
}

/// The CLI side: serves effects from a matcher and drives operations.
pub struct ReplayServer {
    shared: Arc<Shared>,
    controls: Receiver<UnixStream>,
}

#[derive(Default)]
struct Shared {
    token: String,
    matcher: Mutex<Matcher>,
    divergences: Mutex<Divergences>,
    seeded: Mutex<SeededCalls>,
    order: Mutex<Order>,
    turned: Condvar,
    forward: OnceLock<Forward>,
    fault: Fault,
}

/// What the CLI does with a seeded stream after the hello: it forwards it to
/// the server of its store, or records in the fault why it cannot.
pub type Forward = Box<dyn Fn(Store, UnixStream, &Fault) + Send + Sync>;

/// How long a live call waits for its turn while no other call moves. A fix that changes how
/// many calls an operation makes does not wait: see `Order::may_run`.
pub const TURN_WAIT: Duration = Duration::from_secs(2);

/// Seeded replay: a live state call waits until the calls before it in other operations
/// are done, so a race happens again as in production (decisions 104 and 178).
#[derive(Default)]
struct Order {
    /// (operation, index among its state calls), in the order of this run.
    calls: Vec<(OperationId, usize)>,
    /// Turns asked per operation. Asking for call `k` means call `k - 1` is done.
    asked: HashMap<OperationId, usize>,
    finished: HashSet<OperationId>,
}

impl Order {
    fn may_run(&self, operation: &OperationId, index: usize) -> bool {
        let this = (operation.clone(), index);
        let at = self.calls.iter().position(|c| *c == this).unwrap_or(0);
        let mut others = self.calls[..at].iter().filter(|(id, _)| id != operation);
        others.all(|(other, j)| {
            let asked = self.asked.get(other).is_some_and(|asked| *asked >= j + 2);
            asked || self.finished.contains(other)
        })
    }
}

/// A database or cache call that seeded replay orders. A connect is driver work.
pub fn is_ordered_state_call(call: &Call) -> bool {
    (call.statement()).is_some_and(|(_, statement, _)| statement != "CONNECT")
}

/// The live calls of a seeded replay, in arrival order. At most `SEEDED_ROWS`
/// are kept: a replay that makes more is incomplete.
#[derive(Clone, Debug, Default)]
pub struct SeededCalls {
    pub calls: Vec<SeededCall>,
    pub overflow: bool,
    /// The first operation whose turn did not come in `TURN_WAIT`.
    pub stalled: Option<OperationId>,
    /// The first failure of a seeded stream (decision 183).
    pub fault: Option<String>,
}

/// A call that had no recording, and the operation that made it.
#[derive(Clone, Debug, PartialEq)]
pub struct Unrecorded {
    pub operation: OperationId,
    pub call: Call,
    /// Seeded replay: the table or collection that the read can address
    /// where the capture never read. An answer gives its rows or documents.
    pub unread: Option<Unread>,
    /// Seeded replay: what the read found in the seeded database, as an
    /// answer file holds it, when it found rows or documents (decision 293).
    pub found: Option<Value>,
}

/// Why replay stopped. `unrecorded` is the call when one had no recording,
/// so `--answer` can fill it in.
#[derive(Clone, Debug, PartialEq)]
pub struct Divergence {
    pub reason: String,
    pub unrecorded: Option<Unrecorded>,
}

impl Divergence {
    /// A divergence with no call: the replay stopped for another reason.
    pub fn text(reason: impl Into<String>) -> Divergence {
        let (reason, unrecorded) = (reason.into(), None);
        Divergence { reason, unrecorded }
    }

    /// A divergence at `call` of `operation`, which had no recording.
    pub fn at(
        reason: String,
        operation: &OperationId,
        call: &Call,
        unread: Option<(Unread, Option<Value>)>,
    ) -> Self {
        let (unread, found) = unread.unzip();
        let unrecorded = Some(Unrecorded {
            operation: operation.clone(),
            call: call.clone(),
            unread,
            found: found.flatten(),
        });
        Divergence { reason, unrecorded }
    }
}

/// The calls that had no recording, in order. Only the first few are kept,
/// because an app that catches the error can make many more calls.
#[derive(Default)]
struct Divergences {
    count: usize,
    kept: Vec<Divergence>,
    /// A database or cache call had no recording: seeded replay can still prove the fix.
    at_state: bool,
    /// The first of each operation, which seeded replay reads, and if one did not fit
    /// (decision 333): a retry in many prefix operations must not hide the target.
    firsts: Vec<Divergence>,
    firsts_cut: bool,
}

const KEPT_DIVERGENCES: usize = 16;
/// More than a capture holds: the startup, the prefix, the children, and the target.
const KEPT_OPERATIONS: usize = PREFIX_OPERATIONS + CHILD_OPERATIONS + 2;

impl ReplayServer {
    pub fn bind(path: &Path, token: String, matcher: Matcher) -> Result<ReplayServer, ServeError> {
        let listener = UnixListener::bind(path)?;
        let shared = Arc::new(Shared {
            token,
            matcher: Mutex::new(matcher),
            ..Shared::default()
        });
        let (sender, controls) = channel();
        let accept_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new().name("reproit-replay-accept".into());
        thread.spawn(move || accept_loop(&listener, &accept_shared, &sender))?;
        Ok(ReplayServer { shared, controls })
    }

    /// Waits until the app finished startup and opened its control channel.
    pub fn accept_control(&self, timeout: Duration) -> Result<ControlChannel, ServeError> {
        let stream = self.controls.recv_timeout(timeout);
        let stream = stream.map_err(|_| ServeError::NoConnection(timeout))?;
        Ok(ControlChannel(stream))
    }

    pub fn startup_new(&self) -> u32 {
        self.shared.matcher.lock().map_or(0, |m| m.startup_new)
    }

    pub fn divergence_count(&self) -> usize {
        self.shared.divergences.lock().map_or(0, |d| d.count)
    }

    /// The first call without a recording after the first `count` ones.
    pub fn divergence_since(&self, count: usize) -> Option<Divergence> {
        let divergences = self.shared.divergences.lock().ok()?;
        (divergences.count > count).then_some(())?;
        let kept = &divergences.kept;
        let found = kept.get(count).or(kept.last()).cloned();
        Some(found.unwrap_or_else(|| Divergence::text("a call had no recording")))
    }

    /// The first call without a recording of each operation, in order, or
    /// `None` when there were too many operations to keep.
    pub fn divergences(&self) -> Option<Vec<Divergence>> {
        let divergences = self.shared.divergences.lock().ok()?;
        (!divergences.firsts_cut).then(|| divergences.firsts.clone())
    }

    /// The call where the recording of the crash target ended (decision 266).
    pub fn recording_end(&self) -> Option<String> {
        Some(self.shared.matcher.lock().ok()?.ended()?.1.to_owned())
    }

    /// The first call past a cut, other than the crash (decision 306).
    pub fn past_cut(&self) -> Option<ReplayEnd> {
        let matcher = self.shared.matcher.lock().ok()?;
        let (operation, call) = matcher.past_cut()?;
        let at = format!("replay asked for {call} past the cut of operation {operation}");
        Some(ReplayEnd::PastCut(at + ", which reached the effect limit"))
    }

    /// True when a database or cache call had no recording.
    pub fn diverged_at_state(&self) -> bool {
        self.shared.divergences.lock().is_ok_and(|d| d.at_state)
    }

    /// Seeded replay: live state calls run in `order` (`Turns::order`).
    pub fn keep_order(&self, order: Vec<(OperationId, usize)>) {
        _ = (self.shared.order.lock()).map(|mut kept| kept.calls = order);
    }

    /// Seeded replay: an operation ended, so its turns are all done.
    pub fn finished(&self, operation: &OperationId) {
        _ = (self.shared.order.lock()).map(|mut o| o.finished.insert(operation.clone()));
        self.shared.turned.notify_all();
    }

    pub fn seeded_calls(&self) -> SeededCalls {
        let calls = self.shared.seeded.lock();
        let mut calls = calls.map_or_else(|_| SeededCalls::default(), |s| s.clone());
        calls.fault = self.shared.fault.first();
        calls
    }

    /// Seeded replay: takes each seeded stream after its hello. Set once.
    pub fn forward_seeded(&self, forward: Forward) {
        _ = self.shared.forward.set(forward);
    }
}

fn accept_loop(listener: &UnixListener, shared: &Arc<Shared>, controls: &Sender<UnixStream>) {
    for mut stream in listener.incoming().filter_map(Result::ok) {
        let Ok(Some(SdkMessage::Hello {
            token,
            channel,
            store,
            ..
        })) = read_frame::<SdkMessage>(&mut stream)
        else {
            continue;
        };
        if token != shared.token {
            let wrong = store.map(|s| format!("a seeded {} stream had a wrong token", s.name()));
            _ = wrong.map(|text| shared.fault.record(text));
            continue;
        }
        let running = match (channel, store) {
            (Channel::Control, None) => controls.send(stream).is_ok(),
            (Channel::Effects, None) => {
                let shared = Arc::clone(shared);
                let thread = std::thread::Builder::new().name("reproit-replay-effects".into());
                thread.spawn(move || serve_effects(stream, &shared)).is_ok()
            }
            (Channel::Seeded, Some(store)) => {
                let name = store.name();
                let none = || format!("the app opened a seeded {name} stream, but no store runs");
                match shared.forward.get() {
                    Some(forward) => forward(store, stream, &shared.fault),
                    None => shared.fault.record(none()),
                }
                true
            }
            _ => true,
        };
        if !running {
            return;
        }
    }
}

fn serve_effects(mut stream: UnixStream, shared: &Shared) {
    loop {
        let reply = match read_frame::<SdkMessage>(&mut stream) {
            Ok(Some(SdkMessage::Effect {
                id,
                operation_id,
                call,
                ..
            })) => answer(shared, id, &operation_id, &call),
            Ok(Some(SdkMessage::Turn { operation_id })) => {
                wait_for_turn(shared, &operation_id);
                CliMessage::Go
            }
            Ok(Some(SdkMessage::Seeded(call))) => {
                _ = (shared.matcher.lock()).map(|mut m| m.ran_live(&call.operation_id, &call.call));
                if let Ok(mut seeded) = shared.seeded.lock() {
                    let room = seeded.calls.len() < SEEDED_ROWS;
                    seeded.overflow |= !room;
                    seeded.calls.extend(room.then_some(call));
                }
                continue;
            }
            _ => return,
        };
        if write_frame(&mut stream, &reply).is_err() {
            return;
        }
    }
}

/// The recorded result of a call, or its divergence, counted unless at the crash or past a cut.
fn answer(shared: &Shared, id: u64, operation: &OperationId, call: &Call) -> CliMessage {
    let at = |end: Option<(&OperationId, &str)>| end.is_some_and(|(id, _)| id == operation);
    let ended = |m: &Matcher| at(m.ended()) || at(m.past_cut());
    let answer = (shared.matcher.lock()).map(|mut m| (m.answer(operation, call), ended(&m)));
    let (answer, ended) = answer.unwrap_or_else(|_| (Err("replay matcher failed".into()), false));
    let reason = match answer {
        Ok((seq, result)) => return CliMessage::Result { id, seq, result },
        Err(reason) => reason,
    };
    if !ended && let Ok(mut divergences) = shared.divergences.lock() {
        let d = &mut *divergences;
        d.count += 1;
        d.at_state |= call.statement().is_some();
        let divergence = Divergence::at(reason.clone(), operation, call, None);
        let mine = |u: &Unrecorded| u.operation == *operation;
        let of = |first: &Divergence| first.unrecorded.as_ref().is_some_and(mine);
        if !d.firsts.iter().any(of) {
            d.firsts_cut |= d.firsts.len() >= KEPT_OPERATIONS;
            d.firsts.extend((!d.firsts_cut).then(|| divergence.clone()));
        }
        let room = d.kept.len() < KEPT_DIVERGENCES;
        d.kept.extend(room.then_some(divergence));
    }
    CliMessage::Diverged { id, reason }
}

fn wait_for_turn(shared: &Shared, operation: &OperationId) {
    let Ok(mut order) = shared.order.lock() else {
        return;
    };
    let index = order.asked.get(operation).copied().unwrap_or(0);
    order.asked.insert(operation.clone(), index + 1);
    shared.turned.notify_all();
    // A long chain of turns that each come in time is no stall (decision 430).
    let moves = |o: &Order| o.asked.values().sum::<usize>() + o.finished.len();
    let mut last = (moves(&order), Instant::now());
    while !order.may_run(operation, index) {
        if moves(&order) != last.0 {
            last = (moves(&order), Instant::now());
        }
        let left = TURN_WAIT.saturating_sub(last.1.elapsed());
        // The run left the recorded order, so a pass proves nothing (decision 126).
        if left.is_zero() {
            if let Ok(mut seeded) = shared.seeded.lock() {
                seeded.stalled.get_or_insert_with(|| operation.clone());
            }
            return;
        }
        let Ok((next, _)) = shared.turned.wait_timeout(order, left) else {
            return;
        };
        order = next;
    }
}

/// The CLI end of the control channel.
pub struct ControlChannel(UnixStream);

impl ControlChannel {
    /// Runs one recorded operation and waits for its outcome.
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
        let operation = RunOperation {
            id: operation.id.clone(),
            name: operation.name.clone(),
            parent: operation.parent.clone(),
            input: operation.input.clone(),
            body_bytes: padded_length(&operation.input),
        };
        write_frame(&mut self.0, &CliMessage::Run { operation })
    }

    /// The next outcome of a started operation, in the order they finish.
    pub fn next_outcome(&mut self, timeout: Duration) -> Result<(OperationId, Ran), ServeError> {
        self.0.set_read_timeout(Some(timeout))?;
        loop {
            let message = read_frame::<SdkMessage>(&mut self.0)?.ok_or(ServeError::Closed)?;
            if let SdkMessage::Outcome(ran) = message {
                return Ok((ran.operation_id.clone(), ran));
            }
        }
    }

    pub fn shutdown(mut self) {
        let _ = write_frame(&mut self.0, &CliMessage::Shutdown);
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
    hello: (PathBuf, [String; 3]),
}

impl ReplayClient {
    pub fn connect(path: &Path, token: &str, sdk: &str, version: &str) -> Result<Self, ServeError> {
        let stream = connect(path, [token, sdk, version], Channel::Effects, None)?;
        Ok(ReplayClient {
            stream: Mutex::new(stream),
            next_id: AtomicU64::new(0),
            hello: (path.to_owned(), [token, sdk, version].map(str::to_owned)),
        })
    }

    /// Seeded replay: waits until the next database or cache call of `operation` may run.
    /// It blocks, so it uses its own connection, and other operations go on meanwhile.
    pub fn turn(&self, operation: &OperationId) -> Result<(), ServeError> {
        let hello = self.hello.1.each_ref().map(String::as_str);
        let mut stream = connect(&self.hello.0, hello, Channel::Effects, None)?;
        let operation_id = operation.clone();
        write_frame(&mut stream, &SdkMessage::Turn { operation_id })?;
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
        let message = SdkMessage::Seeded(SeededCall {
            operation_id: operation.clone(),
            seq,
            call: call.clone(),
            result: result.clone(),
        });
        write_frame(&mut *self.lock()?, &message)
    }

    /// The recorded result of `call` and its recorded position.
    pub fn effect(
        &self,
        operation: &OperationId,
        seq: u32,
        call: &Call,
    ) -> Result<(u32, Value), ReplayError> {
        let asked = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = SdkMessage::Effect {
            id: asked,
            operation_id: operation.clone(),
            seq,
            call_key: call.key(),
            call: call.clone(),
        };
        let mut stream = self.lock()?;
        write_frame(&mut *stream, &message)?;
        match read_frame::<CliMessage>(&mut *stream)? {
            Some(CliMessage::Result { id, seq, result }) if id == asked => Ok((seq, result)),
            Some(CliMessage::Diverged { reason, .. }) => Err(ReplayError::Diverged(reason)),
            Some(other) => Err(ServeError::Message(format!("unexpected reply {other:?}")).into()),
            None => Err(ServeError::Closed.into()),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, UnixStream>, ServeError> {
        (self.stream.lock()).map_err(|_| ServeError::Message("replay client lock poisoned".into()))
    }
}

/// The SDK side of the control channel.
pub struct ControlClient(UnixStream);

impl ControlClient {
    pub fn connect(path: &Path, token: &str, sdk: &str, version: &str) -> Result<Self, ServeError> {
        let stream = connect(path, [token, sdk, version], Channel::Control, None)?;
        Ok(ControlClient(stream))
    }

    /// A second handle on the same channel, so the SDK can send outcomes
    /// while a thread waits for the next operation.
    pub fn try_clone(&self) -> Result<ControlClient, ServeError> {
        Ok(ControlClient(self.0.try_clone()?))
    }

    /// Ends the channel for every handle, which wakes a waiting reader.
    pub fn close(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }

    /// The next operation to run, or `None` when the CLI is done.
    pub fn next_operation(&mut self) -> Result<Option<RunOperation>, ServeError> {
        match read_frame::<CliMessage>(&mut self.0)? {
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
        let ran = Ran {
            operation_id,
            outcome,
            handled,
            peak_memory_bytes: crate::memory::peak_bytes(),
        };
        write_frame(&mut self.0, &SdkMessage::Outcome(ran))
    }
}

/// Connects and says hello with the token, the SDK name, and its version.
pub(crate) fn connect(
    path: &Path,
    hello: [&str; 3],
    channel: Channel,
    store: Option<Store>,
) -> Result<UnixStream, ServeError> {
    let mut stream = UnixStream::connect(path)?;
    let [token, sdk, version] = hello.map(str::to_owned);
    let hello = SdkMessage::Hello {
        token,
        sdk,
        version,
        channel,
        store,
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
    use reproit_record::System;

    /// Regression (trial 69, decision 434): Fastify refused a body of 900,067
    /// bytes from its length (413). The mask of the part it read is 41 bytes,
    /// and replay sent only those, so Fastify parsed them in place of the
    /// refusal. The SDK now pads to the declared length.
    #[test]
    fn a_body_that_a_mask_or_json_made_shorter_is_sent_at_its_declared_length() {
        let input = |length: &str, body: Body| Input::Http {
            method: "POST".into(),
            path: "/customers".into(),
            headers: vec![("Content-Length".into(), length.into())],
            body,
        };
        let mask = || Body::Text {
            text: format!("redacted-{}", "4".repeat(32)),
        };
        assert_eq!(padded_length(&input("900067", mask())), Some(900_067));
        let json = Body::Json {
            value: json!({"name": "redacted-0"}),
        };
        assert_eq!(padded_length(&input("70", json.clone())), Some(70));
        // Not shorter, over the limit, plain text, or no body: as recorded.
        assert_eq!(padded_length(&input("41", mask())), None);
        let over = (PADDED_BODY_BYTES + 1).to_string();
        assert_eq!(padded_length(&input(&over, mask())), None);
        let at = PADDED_BODY_BYTES.to_string();
        assert_eq!(padded_length(&input(&at, mask())), Some(PADDED_BODY_BYTES));
        let text = Body::Text { text: "a=1".into() };
        assert_eq!(padded_length(&input("70", text)), None);
        assert_eq!(padded_length(&input("70", Body::Empty)), None);
        let job = Input::Job { message: json!({}) };
        assert_eq!(padded_length(&job), None);
        // The run message holds the length only when there is one.
        let frame = |input: Input| {
            let body_bytes = padded_length(&input);
            let id = OperationId::try_from("h1".to_owned()).unwrap();
            let run = RunOperation {
                id,
                name: "POST /customers".into(),
                parent: None,
                input,
                body_bytes,
            };
            serde_json::to_value(run).unwrap()
        };
        assert_eq!(frame(input("900067", mask()))["body_bytes"], json!(900_067));
        assert!(frame(input("41", mask())).get("body_bytes").is_none());
    }

    /// The stand-in file of decision 325: none before the seed writes it,
    /// and a file that is too large or not JSON is an error.
    #[test]
    fn a_stand_in_file_is_read_whole_and_within_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stand-ins.json");
        assert_eq!(read_stand_ins(&path), Ok(None));
        std::fs::write(&path, r#"{"redacted-0": "1"}"#).unwrap();
        let read = read_stand_ins(&path).unwrap().unwrap();
        assert_eq!(read.get("redacted-0").map(String::as_str), Some("1"));
        std::fs::write(&path, "[").unwrap();
        assert!(read_stand_ins(&path).is_err());
        let limit = usize::try_from(STAND_INS_MAX_BYTES).unwrap();
        let at_limit = format!(r#"{{"a": "{}"}}"#, "b".repeat(limit - 9));
        std::fs::write(&path, &at_limit).unwrap();
        assert_eq!(at_limit.len(), limit);
        assert!(read_stand_ins(&path).is_ok());
        std::fs::write(&path, format!("{at_limit} ")).unwrap();
        let error = read_stand_ins(&path).unwrap_err();
        assert!(error.contains("more than"), "{error}");
    }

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
                    system: System::Postgres,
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
        let divergence = server.divergence_since(0).unwrap();
        assert!(divergence.reason.contains("database SELECT 1"));
        // The call itself reaches the CLI, so `port --answer` can name it.
        let unrecorded = divergence.unrecorded.unwrap();
        assert_eq!(unrecorded.operation, target.id);
        assert_eq!(unrecorded.call.summary(), "database SELECT 1 []");
        assert!(server.diverged_at_state());
    }

    /// Decision 333: in seeded replay a retry made 20 prefix operations
    /// diverge, more than `KEPT_DIVERGENCES`. The first of each operation is
    /// still kept, so the target's own end decides, not the first prefix one.
    #[test]
    fn the_first_divergence_of_each_operation_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let server = ReplayServer::bind(
            &dir.path().join("r.sock"),
            "t".into(),
            Matcher::new(&capture),
        )
        .unwrap();
        let random = Call::Random {
            bytes: 12,
            api: Some("ObjectId".into()),
        };
        for n in 0..20 {
            let operation = OperationId::try_from(format!("p{n}")).unwrap();
            answer(&server.shared, 0, &operation, &random);
            answer(&server.shared, 0, &operation, &random);
        }
        answer(&server.shared, 0, &capture.target.id, &random);
        assert_eq!(server.divergence_count(), 41);
        let firsts = server.divergences().unwrap();
        assert_eq!(firsts.len(), 21);
        let last = firsts.last().and_then(|d| d.unrecorded.as_ref()).unwrap();
        assert_eq!(last.operation, capture.target.id);
        for n in 20..=KEPT_OPERATIONS {
            let operation = OperationId::try_from(format!("p{n}")).unwrap();
            answer(&server.shared, 0, &operation, &random);
        }
        assert!(
            server.divergences().is_none(),
            "too many operations to keep"
        );
    }

    /// A and B read, then write, as in a recorded race: A read (1), B read
    /// (2), A write (3), B write (4). B's read must wait for A's read, and
    /// A's write for B's read.
    #[test]
    fn live_state_calls_keep_their_recorded_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.sock");
        let call = Call::Database {
            system: System::Postgres,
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
        server.keep_order(crate::turns::Turns::of(&[&a, &b, &c]).order());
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
        // Regression (trial 4): a stalled turn left the recorded order, so a
        // pass of this run must not give `fixed`. A's second turn stalled
        // first, because B neither asked again nor ended.
        let stalled = server.seeded_calls().stalled.map(|id| id.to_string());
        assert_eq!(stalled, Some("ha".into()));
    }

    /// Regression (decision 430): a turn that waits behind a chain of turns
    /// that each come in time is no stall, also when the chain takes longer
    /// than `TURN_WAIT` in all. On the Windows test VM, 39 turns of a Python
    /// app came one by one in more than 2 s, and the fix gave `diverged`.
    #[test]
    fn a_chain_of_turns_that_each_come_in_time_is_no_stall() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.sock");
        let call = Call::Database {
            system: System::Postgres,
            sql: "SELECT 1".into(),
            params: vec![],
        };
        let operation = |id: &str, at: u64| {
            let mut capture =
                capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
            capture.target.id = OperationId::try_from(id.to_owned()).unwrap();
            let mut effect = reproit_record::Effect::new(0, call.clone(), json!({"ok": 1}));
            effect.at_us = Some(at);
            capture.target.effects.push(effect);
            capture.target
        };
        let chain = [operation("ha", 1), operation("hb", 2), operation("hc", 3)];
        let capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let server = ReplayServer::bind(&path, "t".into(), Matcher::new(&capture)).unwrap();
        server.keep_order(crate::turns::Turns::of(&chain.iter().collect::<Vec<_>>()).order());
        let client = Arc::new(ReplayClient::connect(&path, "t", "test", "0").unwrap());
        let last = chain[2].id.clone();
        let waiting = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || client.turn(&last).unwrap())
        };
        let started = Instant::now();
        // Each turn before the last comes and ends within `TURN_WAIT`, and the two together take
        // longer than `TURN_WAIT`.
        let gap = TURN_WAIT * 3 / 4;
        for earlier in &chain[..2] {
            client.turn(&earlier.id).unwrap();
            std::thread::sleep(gap);
            server.finished(&earlier.id);
        }
        waiting.join().unwrap();
        assert!(started.elapsed() > TURN_WAIT);
        assert_eq!(server.seeded_calls().stalled, None, "no turn stalled");
    }

    /// Decision 338: a seeded hello with the token hands the stream, after
    /// the hello, to the forward. A wrong token, or no store that runs,
    /// closes it, and the run reports the fault.
    #[test]
    fn a_seeded_hello_hands_its_stream_to_the_forward() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.sock");
        let capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let server = ReplayServer::bind(&path, "t".into(), Matcher::new(&capture)).unwrap();
        let hello = |token: &str| {
            let stream = connect(
                &path,
                [token, "test", "0"],
                Channel::Seeded,
                Some(Store::Mysql),
            );
            let mut stream = stream.unwrap();
            stream.write_all(b"after the hello").unwrap();
            stream
        };
        let fault_after = |mut stream: UnixStream| {
            let mut rest = Vec::new();
            _ = stream.read_to_end(&mut rest);
            assert!(rest.is_empty(), "the stream is closed");
            server.seeded_calls().fault
        };
        let fault = fault_after(hello("t")).unwrap();
        assert!(
            fault.contains("seeded mysql stream, but no store runs"),
            "{fault}"
        );
        let (sent, got) = channel();
        let sent = Mutex::new(sent);
        server.forward_seeded(Box::new(move |store, mut stream, _| {
            let mut first = [0_u8; 15];
            stream.read_exact(&mut first).unwrap();
            _ = sent.lock().unwrap().send((store, first));
        }));
        let _kept = hello("t");
        let (store, first) = got.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((store, &first), (Store::Mysql, b"after the hello"));
        let wrong = ReplayServer::bind(
            &dir.path().join("w.sock"),
            "t".into(),
            Matcher::new(&capture),
        );
        let wrong = wrong.unwrap();
        wrong.forward_seeded(Box::new(|_, _, _| {
            panic!("a wrong token is never forwarded")
        }));
        let mut stream = connect(
            &dir.path().join("w.sock"),
            ["x", "test", "0"],
            Channel::Seeded,
            Some(Store::Redis),
        )
        .unwrap();
        _ = stream.read_to_end(&mut Vec::new());
        let fault = wrong.seeded_calls().fault.unwrap();
        assert!(
            fault.contains("seeded redis stream had a wrong token"),
            "{fault}"
        );
    }

    #[test]
    fn seeded_calls_are_kept_up_to_their_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.sock");
        let capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let server = ReplayServer::bind(&path, "t".into(), Matcher::new(&capture)).unwrap();
        let client = ReplayClient::connect(&path, "t", "test", "0").unwrap();
        let call = Call::Database {
            system: System::Postgres,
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
