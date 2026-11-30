//! The crash journal: open operations and recent finished operations in a
//! memory-mapped file, so they outlive a process that crashes.
//!
//! Each record is appended before the hook returns. The operating system
//! keeps the file contents when the process dies, also after `SIGKILL`. A
//! later reader (the supervisor, or the SDK at its next start) finds the
//! operations with no `end` record and turns each into a crash capture.
//!
//! Layout of the file (`JOURNAL_BYTES`):
//!
//! - A header: magic, state (running or clean), the active ring half, a
//!   lossy flag, and the process metadata as JSON.
//! - The startup area. Records go here until the startup operation ends, so
//!   the startup operation is never overwritten.
//! - Two ring halves. When the active half is full, the other half is
//!   started again. A reader reads the older half, then the active half.
//!
//! A record is a 4-byte little-endian length and then JSON. The length is
//! written last, after a zero length after the record, so a reader never
//! sees a partial record. The process holds an exclusive lock on its file
//! while it runs: a journal that can be locked belongs to a process that
//! ended.
//!
//! The journal holds unredacted data, like the process memory. It is private
//! to the user (mode 0600), and redaction runs on each capture made from it.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use memmap2::MmapMut;
use reproit_record::limits::{
    BODY_BYTES, JOURNAL_BYTES, PREFIX_BYTES, PREFIX_OPERATIONS, UPLOAD_CAPTURES,
};
use reproit_record::{
    Body, Call, Crash, CrashKind, CrashSource, Effect, ErrorIdentity, Input, Operation,
    OperationId, OperationKind, Outcome,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::buffer::Recorder;
use crate::memory;

/// The journal directory variable.
pub const ENV_DIR: &str = "REPROIT_JOURNAL_DIR";
/// Journals read in one scan of the directory.
const SCAN_FILES: usize = 64;

const MAGIC: &[u8; 8] = b"RPITJNL1";
const STATE_AT: usize = 8;
const ACTIVE_AT: usize = 12;
const LOSSY_AT: usize = 16;
const META_AT: usize = 64;
const HEADER_BYTES: usize = 4096;
const STARTUP_BYTES: usize = 1024 * 1024;
const HALF_BYTES: usize = (JOURNAL_BYTES - HEADER_BYTES - STARTUP_BYTES) / 2;
const CLEAN: u32 = 1;

/// `REPROIT_JOURNAL_DIR`, or `.reproit/journal` in the working directory.
pub fn dir() -> PathBuf {
    std::env::var_os(ENV_DIR)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(".reproit").join("journal"), PathBuf::from)
}

/// The process that wrote a journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub revision: String,
    pub runtime: String,
    pub sdk_version: String,
    pub pid: u32,
    pub started_at_ms: u64,
    /// The cgroup memory limit when the process started.
    pub memory_limit_bytes: Option<u64>,
}

/// One journal record, as the Rust SDK writes it. The Node.js SDK writes the
/// same JSON.
#[derive(Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Record<'a> {
    Begin {
        id: &'a OperationId,
        name: &'a str,
        parent: Option<&'a OperationId>,
        input: &'a Input,
    },
    Input {
        id: &'a OperationId,
        name: &'a str,
        input: &'a Input,
    },
    Effect {
        id: &'a OperationId,
        call: &'a Call,
        result: &'a Value,
    },
    Incomplete {
        id: &'a OperationId,
        reason: &'a str,
    },
    End {
        id: &'a OperationId,
        status: u16,
        error: Option<&'a ErrorIdentity>,
    },
    /// A fatal error the process saw before it ended: a panic, or an
    /// uncaught exception.
    Fatal {
        id: Option<&'a OperationId>,
        error: &'a ErrorIdentity,
    },
}

/// The writer of this process's journal.
pub struct Journal {
    writer: Mutex<Writer>,
}

struct Writer {
    map: MmapMut,
    /// The start and end of the area being written, and the next position.
    area: (usize, usize),
    position: usize,
    half: Option<usize>,
    /// Holds the lock until the process ends.
    _file: File,
}

impl Journal {
    /// Creates a new journal file in `dir` and locks it.
    pub fn create(dir: &Path, meta: &Meta) -> std::io::Result<Journal> {
        create_private_dir(dir)?;
        let mut random = [0_u8; 4];
        let _ = getrandom::fill(&mut random);
        let name = format!(
            "{}-{}-{}.journal",
            meta.started_at_ms,
            meta.pid,
            hex::encode(random)
        );
        let file = private_options().create_new(true).open(dir.join(name))?;
        file.try_lock().map_err(std::io::Error::other)?;
        file.set_len(JOURNAL_BYTES as u64)?;
        let mut map = memory::map(&file)?;
        let meta_json = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
        if META_AT + 4 + meta_json.len() > HEADER_BYTES {
            return Err(std::io::Error::other("journal metadata is too large"));
        }
        map[META_AT + 4..META_AT + 4 + meta_json.len()].copy_from_slice(&meta_json);
        put_u32(&mut map, META_AT, meta_json.len());
        map[..MAGIC.len()].copy_from_slice(MAGIC);
        Ok(Journal {
            writer: Mutex::new(Writer {
                map,
                area: (HEADER_BYTES, HEADER_BYTES + STARTUP_BYTES),
                position: HEADER_BYTES,
                half: None,
                _file: file,
            }),
        })
    }

    pub fn write(&self, record: &Record<'_>) {
        if let Ok(json) = serde_json::to_vec(record) {
            self.write_json(&json);
        }
    }

    /// Appends one record that is already JSON. A record that does not fit
    /// is dropped, and the journal is marked lossy.
    pub fn write_json(&self, json: &[u8]) {
        if let Ok(mut writer) = self.writer.lock() {
            writer.append(json);
        }
    }

    /// The startup operation ended: later records go to the ring.
    pub fn end_startup(&self) {
        if let Ok(mut writer) = self.writer.lock()
            && writer.half.is_none()
        {
            writer.start_half(0);
        }
    }

    /// The process ends with no unfinished work to report.
    pub fn mark_clean(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            put_u32(&mut writer.map, STATE_AT, CLEAN as usize);
            let _ = writer.map.flush_async();
        }
    }
}

impl Writer {
    fn append(&mut self, json: &[u8]) {
        let needed = 4 + json.len();
        if self.position + needed > self.area.1 {
            match self.half {
                Some(half) if needed <= HALF_BYTES => self.start_half(1 - half),
                _ => {
                    put_u32(&mut self.map, LOSSY_AT, 1);
                    return;
                }
            }
        }
        let start = self.position;
        self.map[start + 4..start + needed].copy_from_slice(json);
        if start + needed + 4 <= self.area.1 {
            put_u32(&mut self.map, start + needed, 0);
        }
        put_u32(&mut self.map, start, json.len());
        self.position = start + needed;
    }

    fn start_half(&mut self, half: usize) {
        let start = HEADER_BYTES + STARTUP_BYTES + half * HALF_BYTES;
        put_u32(&mut self.map, start, 0);
        put_u32(&mut self.map, ACTIVE_AT, half);
        self.area = (start, start + HALF_BYTES);
        self.position = start;
        self.half = Some(half);
    }
}

fn put_u32(map: &mut [u8], at: usize, value: usize) {
    let value = u32::try_from(value).unwrap_or(u32::MAX);
    map[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn get_u32(bytes: &[u8], at: usize) -> usize {
    bytes
        .get(at..at + 4)
        .and_then(|slice| <[u8; 4]>::try_from(slice).ok())
        .map_or(0, |raw| u32::from_le_bytes(raw) as usize)
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// What a journal held when it was read.
#[derive(Debug)]
pub struct Recovered {
    pub meta: Meta,
    pub clean: bool,
    pub lossy: bool,
    pub startup: Option<Operation>,
    /// Finished operations in the order they ended, startup excluded.
    pub finished: Vec<Operation>,
    pub unfinished: Vec<Unfinished>,
}

/// An operation with no `end` record. Its outcome is a placeholder.
#[derive(Debug)]
pub struct Unfinished {
    pub operation: Operation,
    pub incomplete: Option<String>,
    pub fatal: Option<ErrorIdentity>,
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Owned {
    Begin {
        id: OperationId,
        name: String,
        parent: Option<OperationId>,
        input: Value,
    },
    Input {
        id: OperationId,
        name: String,
        input: Value,
    },
    Effect {
        id: OperationId,
        call: Call,
        result: Value,
    },
    Incomplete {
        id: OperationId,
        reason: String,
    },
    End {
        id: OperationId,
        status: u16,
        error: Option<ErrorIdentity>,
    },
    Fatal {
        id: Option<OperationId>,
        error: ErrorIdentity,
    },
}

/// Reads a journal file's bytes. Records after the first damaged one in an
/// area are ignored.
pub fn read(bytes: &[u8]) -> Result<Recovered, String> {
    if bytes.len() != JOURNAL_BYTES || &bytes[..MAGIC.len()] != MAGIC {
        return Err("not a journal file".into());
    }
    let meta_len = get_u32(bytes, META_AT).min(HEADER_BYTES - META_AT - 4);
    let meta: Meta = serde_json::from_slice(&bytes[META_AT + 4..META_AT + 4 + meta_len])
        .map_err(|e| format!("bad journal metadata: {e}"))?;
    let active = get_u32(bytes, ACTIVE_AT).min(1);
    let half = |index: usize| HEADER_BYTES + STARTUP_BYTES + index * HALF_BYTES;
    let areas = [
        (HEADER_BYTES, HEADER_BYTES + STARTUP_BYTES),
        (half(1 - active), half(1 - active) + HALF_BYTES),
        (half(active), half(active) + HALF_BYTES),
    ];
    let mut state = Replay::default();
    for (start, end) in areas {
        let mut at = start;
        while at + 4 <= end {
            let length = get_u32(bytes, at);
            if length == 0 || at + 4 + length > end {
                break;
            }
            let Ok(record) = serde_json::from_slice::<Owned>(&bytes[at + 4..at + 4 + length])
            else {
                break;
            };
            state.apply(record);
            at += 4 + length;
        }
    }
    Ok(state.finish(
        meta,
        get_u32(bytes, STATE_AT) == CLEAN as usize,
        get_u32(bytes, LOSSY_AT) != 0,
    ))
}

#[derive(Default)]
struct Replay {
    open: HashMap<OperationId, Open>,
    order: Vec<OperationId>,
    startup: Option<Operation>,
    finished: Vec<Operation>,
    fatal: HashMap<Option<OperationId>, ErrorIdentity>,
}

struct Open {
    name: String,
    parent: Option<OperationId>,
    input: Option<Input>,
    effects: Vec<Effect>,
    incomplete: Option<String>,
}

impl Replay {
    fn apply(&mut self, record: Owned) {
        match record {
            Owned::Begin {
                id,
                name,
                parent,
                input,
            } => {
                let open = Open {
                    name,
                    parent,
                    input: input_of(input),
                    effects: Vec::new(),
                    incomplete: None,
                };
                if self.open.insert(id.clone(), open).is_none() {
                    self.order.push(id);
                }
            }
            Owned::Input { id, name, input } => {
                if let Some(open) = self.open.get_mut(&id) {
                    open.name = name;
                    open.input = input_of(input);
                }
            }
            Owned::Effect { id, call, result } => {
                if let Some(open) = self.open.get_mut(&id) {
                    let seq = u32::try_from(open.effects.len()).unwrap_or(u32::MAX);
                    open.effects.push(Effect::unkeyed(seq, call, result));
                }
            }
            Owned::Incomplete { id, reason } => {
                if let Some(open) = self.open.get_mut(&id) {
                    open.incomplete.get_or_insert(reason);
                }
            }
            Owned::End { id, status, error } => {
                let Some(open) = self.open.remove(&id) else {
                    return;
                };
                let outcome = Outcome::undigested(status, Vec::new(), Body::Empty, error);
                if let Some((operation, _)) = open.into_operation(id, outcome) {
                    if operation.kind() == OperationKind::Startup {
                        self.startup = Some(operation);
                    } else {
                        self.finished.push(operation);
                    }
                }
            }
            Owned::Fatal { id, error } => {
                self.fatal.entry(id).or_insert(error);
            }
        }
    }

    fn finish(mut self, meta: Meta, clean: bool, lossy: bool) -> Recovered {
        let placeholder = Outcome::undigested(500, Vec::new(), Body::Empty, None);
        let unfinished = self
            .order
            .iter()
            .filter_map(|id| {
                let open = self.open.remove(id)?;
                let fatal = self.fatal.get(&Some(id.clone())).cloned();
                let (operation, incomplete) =
                    open.into_operation(id.clone(), placeholder.clone())?;
                Some(Unfinished {
                    operation,
                    incomplete,
                    fatal,
                })
            })
            .collect();
        Recovered {
            meta,
            clean,
            lossy,
            startup: self.startup,
            finished: self.finished,
            unfinished,
        }
    }
}

impl Open {
    fn into_operation(
        self,
        id: OperationId,
        outcome: Outcome,
    ) -> Option<(Operation, Option<String>)> {
        let operation = Operation {
            id,
            name: self.name,
            parent: self.parent,
            input: self.input?,
            effects: self.effects,
            outcome,
        };
        Some((operation, self.incomplete))
    }
}

/// An input in the record format, or as the Node.js SDK journals it: an HTTP
/// body as `{raw: <base64>, content_type}`, which the engine encodes here.
fn input_of(mut value: Value) -> Option<Input> {
    if let Some(body) = value.pointer_mut("/input/body")
        && let Some(raw) = body.get("raw").and_then(Value::as_str)
    {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
        let content_type = body.get("content_type").and_then(Value::as_str);
        *body = serde_json::to_value(Body::capture(&bytes, content_type, BODY_BYTES)).ok()?;
    }
    serde_json::from_value(value).ok()
}

/// One crash capture to make: the target and what ran before it.
pub struct CrashCapture {
    /// The process that recorded the operations.
    pub meta: Meta,
    pub startup: Operation,
    pub earlier: Vec<Operation>,
    pub target: Operation,
    pub incomplete: Option<String>,
    pub crash: Crash,
}

/// The crash captures for the unfinished operations of `recovered`. When a
/// fatal error names an operation, only that operation is captured: the
/// others were stopped by it.
pub fn crash_captures(
    recovered: Recovered,
    source: CrashSource,
    kind: &CrashKind,
    peak_bytes: Option<u64>,
    reported: &[OperationId],
) -> Vec<CrashCapture> {
    let Some(startup) = recovered.startup else {
        return Vec::new();
    };
    let candidates: Vec<Unfinished> = recovered
        .unfinished
        .into_iter()
        .filter(|item| item.operation.kind() != OperationKind::Task)
        .filter(|item| !reported.contains(&item.operation.id))
        .collect();
    let any_fatal = candidates.iter().any(|item| item.fatal.is_some());
    let earlier = ring(recovered.finished);
    let killed_from_outside = source == CrashSource::Crashed
        && *kind
            == (CrashKind::Signal {
                name: "SIGKILL".into(),
            });
    candidates
        .into_iter()
        .filter(|item| !any_fatal || item.fatal.is_some())
        .take(UPLOAD_CAPTURES)
        .map(|item| {
            let mut target = item.operation;
            target.outcome = crash_outcome(&target.name, source, kind, item.fatal);
            let incomplete = item
                .incomplete
                .or_else(|| {
                    recovered
                        .lossy
                        .then(|| "the journal was above its limit".into())
                })
                .or_else(|| {
                    killed_from_outside.then(|| {
                        "the process was killed from outside (SIGKILL, not out of memory)".into()
                    })
                });
            CrashCapture {
                meta: recovered.meta.clone(),
                startup: startup.clone(),
                earlier: earlier.clone(),
                target,
                incomplete,
                crash: Crash {
                    source,
                    kind: kind.clone(),
                    memory_limit_bytes: recovered.meta.memory_limit_bytes,
                    peak_memory_bytes: peak_bytes,
                },
            }
        })
        .collect()
}

/// The last finished operations within the prefix limits.
fn ring(mut finished: Vec<Operation>) -> Vec<Operation> {
    let skip = finished.len().saturating_sub(PREFIX_OPERATIONS);
    finished.drain(..skip);
    let mut bytes = 0;
    let mut kept: Vec<Operation> = finished
        .into_iter()
        .rev()
        .take_while(|operation| {
            bytes += serde_json::to_vec(operation).map_or(0, |json| json.len());
            bytes <= PREFIX_BYTES
        })
        .collect();
    kept.reverse();
    kept
}

/// The error identity of a crash names how the process ended and the route.
/// A fatal error the process saw adds its frame and message.
fn crash_outcome(
    route: &str,
    source: CrashSource,
    kind: &CrashKind,
    fatal: Option<ErrorIdentity>,
) -> Outcome {
    let how = match (source, kind) {
        (CrashSource::MemoryPressure, _) => "memory_pressure".to_owned(),
        (_, CrashKind::Signal { name }) => format!("crashed:{name}"),
        (_, CrashKind::ExitCode { code }) => format!("crashed:exit_{code}"),
        (_, CrashKind::OutOfMemory) => "crashed:out_of_memory".to_owned(),
        (_, CrashKind::Unknown) => "crashed".to_owned(),
    };
    let (frame, message) = fatal.map_or_else(Default::default, |fatal| {
        (
            fatal.frame,
            format!("{}: {}", fatal.error_type, fatal.message),
        )
    });
    let error = ErrorIdentity {
        error_type: how,
        frame,
        route: route.to_owned(),
        message,
    };
    Outcome::undigested(500, Vec::new(), Body::Empty, Some(error))
}

/// Reads journals in `dir` and returns them with their paths. With
/// `ended`, it reads only the journals of processes that ended (it can lock
/// them) and deletes each one it read. Otherwise it reads only live ones.
pub fn scan(dir: &Path, ended: bool) -> Vec<(PathBuf, Recovered)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "journal"))
        .collect();
    paths.sort();
    paths.truncate(SCAN_FILES);
    let mut found = Vec::new();
    for path in paths {
        let Ok(file) = private_options().open(&path) else {
            continue;
        };
        let locked = file.try_lock().is_ok();
        if locked != ended {
            continue;
        }
        // Mapped, not copied: the supervisor reads live journals when the
        // cgroup is near its memory limit, and a large heap allocation then
        // can make the kernel kill the supervisor too.
        let recovered = memory::map_read(&file).ok().map(|map| read(&map));
        if ended {
            // Delete while the lock is held, so no other reader takes it too.
            let _ = std::fs::remove_file(&path);
        }
        drop(file);
        if let Some(Ok(recovered)) = recovered {
            found.push((path, recovered));
        }
    }
    found
}

/// Turns journals into crash captures and uploads them, through the sink
/// from `reproit.toml` (the same lookup as the SDKs).
pub struct CrashReporter {
    dir: PathBuf,
    recorder: Recorder,
    reported: HashMap<PathBuf, HashSet<OperationId>>,
}

/// Memory figures from the cgroup, when the process has one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    pub limit_bytes: Option<u64>,
    pub peak_bytes: Option<u64>,
}

impl CrashReporter {
    pub fn from_environment(dir: &Path) -> Result<CrashReporter, String> {
        Ok(CrashReporter {
            dir: dir.to_path_buf(),
            recorder: Recorder::for_crashes()?,
            reported: HashMap::new(),
        })
    }

    /// The process that owned each unlocked journal has ended as `kind`.
    /// Queues one `crashed` capture for each unfinished operation, then
    /// deletes the journal. Returns the number of captures queued.
    pub fn report_ended(&self, kind: &CrashKind, memory: Memory) -> usize {
        let mut queued = 0;
        for (path, mut recovered) in scan(&self.dir, true) {
            if recovered.clean {
                continue;
            }
            if recovered.meta.memory_limit_bytes.is_none() {
                recovered.meta.memory_limit_bytes = memory.limit_bytes;
            }
            let reported: Vec<OperationId> = self
                .reported
                .get(&path)
                .map(|ids| ids.iter().cloned().collect())
                .unwrap_or_default();
            let captures = crash_captures(
                recovered,
                CrashSource::Crashed,
                kind,
                memory.peak_bytes,
                &reported,
            );
            queued += self.recorder.submit_crashes(captures);
        }
        queued
    }

    /// Memory use reached the threshold. Queues one `memory_pressure` capture
    /// for each unfinished operation in the live journals that was not
    /// reported before. Returns the number of captures queued.
    pub fn report_pressure(&mut self, memory: Memory) -> usize {
        let mut queued = 0;
        for (path, mut recovered) in scan(&self.dir, false) {
            recovered.meta.memory_limit_bytes = memory.limit_bytes;
            let reported = self.reported.entry(path).or_default();
            recovered
                .unfinished
                .retain(|item| reported.insert(item.operation.id.clone()));
            let captures = crash_captures(
                recovered,
                CrashSource::MemoryPressure,
                &CrashKind::OutOfMemory,
                memory.peak_bytes,
                &[],
            );
            queued += self.recorder.submit_crashes(captures);
        }
        queued
    }

    /// Waits at most `limit` for the queued uploads, then writes the rest to
    /// the spool.
    pub fn finish(self, limit: Duration) {
        self.recorder.uploader().drain(limit);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::http_input;

    fn meta() -> Meta {
        Meta {
            revision: "abcdef0".into(),
            runtime: "rust".into(),
            sdk_version: "0".into(),
            pid: 7,
            started_at_ms: 1,
            memory_limit_bytes: Some(256 << 20),
        }
    }

    fn id(text: &str) -> OperationId {
        OperationId::try_from(text.to_owned()).unwrap()
    }

    fn begin(journal: &Journal, operation: &OperationId, input: &Input) {
        journal.write(&Record::Begin {
            id: operation,
            name: "GET /x",
            parent: None,
            input,
        });
    }

    fn end(journal: &Journal, operation: &OperationId) {
        journal.write(&Record::End {
            id: operation,
            status: 200,
            error: None,
        });
    }

    /// A journal with startup done, `h0` finished, and `h1` open with one
    /// effect.
    fn sample(dir: &Path) -> Journal {
        let journal = Journal::create(dir, &meta()).unwrap();
        let startup = OperationId::startup();
        begin(&journal, &startup, &Input::Startup {});
        end(&journal, &startup);
        journal.end_startup();
        let input = http_input("GET", "/x", Value::Null);
        begin(&journal, &id("h0"), &input);
        end(&journal, &id("h0"));
        begin(&journal, &id("h1"), &input);
        journal.write(&Record::Effect {
            id: &id("h1"),
            call: &Call::Clock {
                source: "wall".into(),
            },
            result: &json!({"ok": 5}),
        });
        journal
    }

    /// The bytes of a journal, also a live one: on Windows the writer's lock
    /// blocks reads through another handle, but not a mapping.
    fn contents(path: &Path) -> Vec<u8> {
        let file = File::open(path).unwrap();
        memory::map_read(&file).unwrap().to_vec()
    }

    fn only_file(dir: &Path) -> PathBuf {
        std::fs::read_dir(dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    }

    #[test]
    fn unfinished_operations_survive_and_become_crash_captures() {
        let dir = tempfile::tempdir().unwrap();
        let journal = sample(dir.path());
        let bytes = contents(&only_file(dir.path()));
        let recovered = read(&bytes).unwrap();
        assert_eq!(recovered.meta, meta());
        assert!(!recovered.clean && !recovered.lossy);
        assert_eq!(recovered.finished.len(), 1);
        assert_eq!(recovered.unfinished.len(), 1);
        assert_eq!(recovered.unfinished[0].operation.effects.len(), 1);
        let kind = CrashKind::Signal {
            name: "SIGSEGV".into(),
        };
        let captures = crash_captures(recovered, CrashSource::Crashed, &kind, Some(9), &[]);
        assert_eq!(captures.len(), 1);
        let error = captures[0].target.outcome.error.clone().unwrap();
        assert_eq!(error.error_type, "crashed:SIGSEGV");
        assert_eq!(error.route, "GET /x");
        assert_eq!(captures[0].earlier.len(), 1);
        assert_eq!(captures[0].crash.memory_limit_bytes, Some(256 << 20));
        assert!(captures[0].incomplete.is_none());
        journal.mark_clean();
        assert!(read(&contents(&only_file(dir.path()))).unwrap().clean);
    }

    #[test]
    fn a_fatal_error_selects_its_operation_and_sigkill_is_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let journal = sample(dir.path());
        begin(&journal, &id("h2"), &http_input("GET", "/y", Value::Null));
        let error = ErrorIdentity {
            error_type: "panic".into(),
            frame: "src/routes.rs:9".into(),
            route: "GET /x".into(),
            message: "boom".into(),
        };
        let bytes = contents(&only_file(dir.path()));
        assert_eq!(read(&bytes).unwrap().unfinished.len(), 2);
        journal.write(&Record::Fatal {
            id: Some(&id("h2")),
            error: &error,
        });
        let bytes = contents(&only_file(dir.path()));
        let kind = CrashKind::Signal {
            name: "SIGKILL".into(),
        };
        let captures = crash_captures(
            read(&bytes).unwrap(),
            CrashSource::Crashed,
            &kind,
            None,
            &[],
        );
        assert_eq!(captures.len(), 1);
        assert_eq!(captures[0].target.id.as_str(), "h2");
        assert_eq!(
            captures[0].target.outcome.error.as_ref().unwrap().frame,
            "src/routes.rs:9"
        );
        assert!(
            captures[0]
                .incomplete
                .as_ref()
                .unwrap()
                .contains("killed from outside")
        );
        let skipped = crash_captures(
            read(&bytes).unwrap(),
            CrashSource::Crashed,
            &CrashKind::Unknown,
            None,
            &[id("h2")],
        );
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].target.id.as_str(), "h1");
    }

    #[test]
    fn a_node_raw_body_is_encoded_and_a_torn_record_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let journal = sample(dir.path());
        let raw = json!({"t": "begin", "id": "h9", "name": "POST /n", "parent": null,
            "input": {"kind": "http", "input": {"method": "POST", "path": "/n",
            "headers": [], "body": {"raw": "eyJhIjoxfQ==", "content_type": "application/json"}}}});
        journal.write_json(raw.to_string().as_bytes());
        let path = only_file(dir.path());
        let mut bytes = contents(&path);
        let recovered = read(&bytes).unwrap();
        let node = &recovered.unfinished[1].operation;
        let Input::Http { body, .. } = &node.input else {
            panic!("not http");
        };
        assert_eq!(
            *body,
            Body::Json {
                value: json!({"a": 1})
            }
        );
        // A length that runs past the area, as a torn write leaves it.
        let at = HEADER_BYTES + STARTUP_BYTES;
        let mut position = at;
        while get_u32(&bytes, position) != 0 {
            position += 4 + get_u32(&bytes, position);
        }
        put_u32(&mut bytes, position, HALF_BYTES);
        assert_eq!(read(&bytes).unwrap().unfinished.len(), 2);
    }

    #[test]
    fn the_journal_limit_holds_at_and_beyond_its_boundary() {
        assert_eq!(JOURNAL_BYTES, 8 * 1024 * 1024);
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::create(dir.path(), &meta()).unwrap();
        assert_eq!(
            std::fs::metadata(only_file(dir.path())).unwrap().len(),
            JOURNAL_BYTES as u64
        );
        // The startup area takes a record that fills it exactly.
        journal.write_json(&vec![b' '; STARTUP_BYTES - 4]);
        let bytes = contents(&only_file(dir.path()));
        assert_eq!(get_u32(&bytes, LOSSY_AT), 0);
        journal.write_json(b"1");
        let bytes = contents(&only_file(dir.path()));
        assert_eq!(
            get_u32(&bytes, LOSSY_AT),
            1,
            "one byte beyond the startup area"
        );
        // In the ring, a record of a whole half fits, and one byte more does not.
        let journal = Journal::create(&dir.path().join("b"), &meta()).unwrap();
        journal.end_startup();
        journal.write_json(&vec![b' '; HALF_BYTES - 4]);
        journal.write_json(&vec![b' '; HALF_BYTES - 3]);
        let path = only_file(&dir.path().join("b"));
        let bytes = contents(&path);
        assert_eq!(
            get_u32(&bytes, HEADER_BYTES + STARTUP_BYTES),
            HALF_BYTES - 4
        );
        assert_eq!(get_u32(&bytes, LOSSY_AT), 1);
    }

    #[test]
    fn the_ring_keeps_the_older_half_and_drops_older_records() {
        let dir = tempfile::tempdir().unwrap();
        let journal = sample(dir.path());
        let input = http_input("GET", "/x", json!({"pad": "x".repeat(100_000)}));
        let mut index = 2;
        // Fill well past two halves: the first operations are overwritten.
        while index < 200 {
            let operation = id(&format!("h{index}"));
            begin(&journal, &operation, &input);
            end(&journal, &operation);
            index += 1;
        }
        let recovered = read(&contents(&only_file(dir.path()))).unwrap();
        assert!(recovered.startup.is_some(), "startup is never overwritten");
        let first = recovered.finished.first().unwrap().id.as_str().to_owned();
        assert_ne!(first, "h0");
        assert_eq!(recovered.finished.last().unwrap().id.as_str(), "h199");
        assert!(recovered.finished.len() > HALF_BYTES / 100_500);
        assert!(!recovered.lossy);
    }

    #[test]
    fn the_prefix_holds_at_most_the_prefix_bytes() {
        assert_eq!(PREFIX_BYTES, 4 * 1024 * 1024);
        let operation = |index: usize| Operation {
            id: id(&format!("h{index}")),
            name: "GET /x".into(),
            parent: None,
            input: http_input("GET", "/x", json!({"pad": "x".repeat(100_000)})),
            effects: vec![],
            outcome: Outcome::undigested(200, vec![], Body::Empty, None),
        };
        let size = serde_json::to_vec(&operation(10)).unwrap().len();
        let fit = PREFIX_BYTES / size;
        assert!(fit < PREFIX_OPERATIONS, "the byte limit must bind first");
        let kept = ring((10..60).map(operation).collect());
        let total: usize = kept
            .iter()
            .map(|op| serde_json::to_vec(op).unwrap().len())
            .sum();
        // At the limit: as many as fit. Beyond it: one more does not.
        assert_eq!(kept.len(), fit);
        assert!(total <= PREFIX_BYTES && total + size > PREFIX_BYTES);
        assert_eq!(kept.last().unwrap().id.as_str(), "h59");
    }

    #[test]
    fn scan_reads_only_ended_journals_and_deletes_them() {
        let dir = tempfile::tempdir().unwrap();
        let journal = sample(dir.path());
        assert!(
            scan(dir.path(), true).is_empty(),
            "a live journal is locked"
        );
        assert_eq!(scan(dir.path(), false).len(), 1);
        drop(journal);
        let ended = scan(dir.path(), true);
        assert_eq!(ended.len(), 1);
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }
}
