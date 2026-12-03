//! The crash journal: open operations and recent finished operations in a
//! memory-mapped file, so they outlive a process that crashes, also after
//! `SIGKILL`. A later reader (the supervisor, or the SDK at its next start)
//! turns each operation with no `end` record into a crash capture. The file
//! layout and the lock are in `docs/design.md`, decisions 48 to 51. Records
//! are redacted before they are written (`redact::Redactor::journal`), and
//! sealed (`seal`, decision 176).

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use memmap2::MmapMut;
use reproit_record::limits::{BODY_BYTES, JOURNAL_MIB_MAX, JOURNAL_MIN_BYTES, UPLOAD_CAPTURES};
use reproit_record::{
    Body, Call, Capture, Crash, CrashKind, CrashSource, Effect, ErrorIdentity, Input, Operation,
    OperationId, OperationKind, Outcome, Revision,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::buffer::{Recorder, Ring, request_id};
use crate::memory;

pub mod seal;

use self::seal::{JournalKey, OVERHEAD, Opener, RecordKey};

/// Journals read in one scan of the directory.
const SCAN_FILES: usize = 64;
/// How long an ended journal sealed with another key stays for its own
/// supervisor, which reads it when its child ends.
const OTHER_KEY_GRACE: Duration = Duration::from_secs(60);
/// A journal with sealed records. Journals from before decision 176 have
/// `PLAIN_MAGIC` and plain JSON records, and are still read.
const MAGIC: &[u8; 8] = b"RPITJNL2";
const PLAIN_MAGIC: &[u8; 8] = b"RPITJNL1";
pub const STATE_AT: usize = 8;
pub const ACTIVE_AT: usize = 12;
pub const LOSSY_AT: usize = 16;
const SALT_AT: usize = 20;
const CHECK_AT: usize = SALT_AT + seal::SALT_BYTES;
const META_AT: usize = 64;
pub const HEADER_BYTES: usize = 4096;
pub const STARTUP_BYTES: usize = 1024 * 1024;
pub const RING_AT: usize = HEADER_BYTES + STARTUP_BYTES;
pub const CLEAN: usize = 1;
/// A larger sealing buffer is freed after its record.
const SCRATCH_KEPT_BYTES: usize = 1024 * 1024;

/// The journal size: `[capture] journal_mib`, or an eighth of the cgroup
/// memory limit when that is smaller, and at least `JOURNAL_MIN_BYTES`.
/// Written pages count as cgroup memory until the kernel drops them, so a
/// full journal must not bring the container near its limit (decision 84).
pub fn size_for(memory_limit_bytes: Option<u64>, journal_mib: u32) -> usize {
    let configured = u64::from(journal_mib.min(JOURNAL_MIB_MAX)) << 20;
    let eighth = memory_limit_bytes.map_or(configured, |limit| limit / 8);
    let bytes = eighth.min(configured).max(JOURNAL_MIN_BYTES);
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

pub fn half_bytes(len: usize) -> usize {
    (len - RING_AT) / 2
}

/// `REPROIT_JOURNAL_DIR`, or `.reproit/journal` in the working directory.
pub fn dir() -> PathBuf {
    std::env::var_os("REPROIT_JOURNAL_DIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(".reproit").join("journal"), PathBuf::from)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub revision: String,
    pub runtime: String,
    pub sdk_version: String,
    pub pid: u32,
    pub started_at_ms: u64,
    /// The cgroup memory limit when the process started.
    pub memory_limit_bytes: Option<u64>,
}

/// One journal record. The Node.js SDK writes the same JSON, with an HTTP
/// body as `{raw: <base64>, content_type}`, so an input is read as JSON.
#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Record {
    Begin {
        id: OperationId,
        name: String,
        parent: Option<OperationId>,
        input: Value,
        /// `Span::start_us`. Journals written before step 12 have none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_us: Option<u64>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_us: Option<u64>,
    },
    /// A panic or uncaught exception that may end the process.
    Fatal {
        id: Option<OperationId>,
        error: ErrorIdentity,
    },
}

/// An effect record as JSON, made from references: record mode writes one for
/// every hooked call, and cloning the result costs more than writing it. The
/// caller serializes before it takes a lock.
pub fn effect_json(id: &OperationId, call: &Call, result: &Value) -> Option<String> {
    let (id, call, result) = (to_json(id)?, to_json(call)?, to_json(result)?);
    Some(format!(
        r#"{{"t":"effect","id":{id},"call":{call},"result":{result}}}"#
    ))
}

fn to_json(value: &(impl Serialize + ?Sized)) -> Option<String> {
    serde_json::to_string(value).ok()
}

pub struct Journal {
    writer: Mutex<Writer>,
    /// Holds the lock until the process ends.
    file: File,
    path: PathBuf,
    /// Opens this journal for `want`.
    key: JournalKey,
}

struct Writer {
    map: MmapMut,
    /// The start and end of the area being written.
    area: (usize, usize),
    position: usize,
    half: Option<usize>,
    record_key: RecordKey,
    /// The nonce of the next record. Only this writer seals with the record
    /// key, under the lock, so no nonce is used twice.
    seq: u64,
    /// The record being sealed. It keeps its capacity between records.
    scratch: Vec<u8>,
}

impl Journal {
    /// Creates a journal whose records are sealed with `key`.
    pub fn create(
        dir: &Path,
        meta: &Meta,
        bytes: usize,
        key: &JournalKey,
    ) -> std::io::Result<Journal> {
        let (salt, record_key, check) = key.new_journal()?;
        let mut random = [0_u8; 4];
        let _ = getrandom::fill(&mut random);
        let (started, pid, random) = (meta.started_at_ms, meta.pid, hex::encode(random));
        let path = dir.join(format!("{started}-{pid}-{random}.journal"));
        let file = create_private(&path)?;
        file.try_lock().map_err(std::io::Error::other)?;
        if let Err(error) = memory::allocate(&file, bytes as u64) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        let mut map = memory::map(&file)?;
        let meta = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
        let Some(slot) = map.get_mut(META_AT + 4..META_AT + 4 + meta.len()) else {
            return Err(std::io::Error::other("journal metadata is too large"));
        };
        slot.copy_from_slice(&meta);
        put_u32(&mut map, META_AT, meta.len());
        map[SALT_AT..SALT_AT + salt.len()].copy_from_slice(&salt);
        map[CHECK_AT..CHECK_AT + check.len()].copy_from_slice(&check);
        map[..MAGIC.len()].copy_from_slice(MAGIC);
        let area = (HEADER_BYTES, HEADER_BYTES + STARTUP_BYTES);
        let writer = Writer {
            map,
            area,
            position: area.0,
            half: None,
            record_key,
            seq: 0,
            scratch: Vec::new(),
        };
        Ok(Journal {
            writer: Mutex::new(writer),
            file,
            path,
            key: key.clone(),
        })
    }

    /// The key that opens this journal.
    pub fn key(&self) -> &JournalKey {
        &self.key
    }

    /// Deletes the file after a clean end. The mapping stays valid, so a
    /// late write still has memory to go to (on Windows the file goes when
    /// the process ends).
    pub fn delete(&self) -> std::io::Result<()> {
        std::fs::remove_file(&self.path)
    }

    /// A read-only view of this journal, through the handle that holds the
    /// lock (on Windows the lock blocks reads through other handles).
    pub fn view(&self) -> std::io::Result<memmap2::Mmap> {
        memory::map_read(&self.file)
    }

    pub fn half_bytes(&self) -> usize {
        self.writer.lock().map_or(0, |w| half_bytes(w.map.len()))
    }

    /// Seals and appends one record that is already JSON. A record that
    /// does not fit is dropped, and the journal is marked lossy.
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
            put_u32(&mut writer.map, STATE_AT, CLEAN);
            let _ = writer.map.flush_async();
        }
    }
}

impl Writer {
    /// Writes the sealed record, then a zero length after it, then its
    /// length, so a reader never sees a partial record.
    fn append(&mut self, json: &[u8]) {
        let sealed_len = OVERHEAD + json.len();
        let needed = 4 + sealed_len;
        if self.position + needed > self.area.1 {
            match self.half {
                Some(half) if needed <= half_bytes(self.map.len()) => self.start_half(1 - half),
                _ => return put_u32(&mut self.map, LOSSY_AT, 1),
            }
        }
        // Sealed outside the map, so the plain JSON never reaches a page
        // that the kernel can write to disk.
        self.scratch.clear();
        self.scratch.resize(sealed_len, 0);
        self.scratch[8..8 + json.len()].copy_from_slice(json);
        if !self.record_key.seal(self.seq, &mut self.scratch) {
            return put_u32(&mut self.map, LOSSY_AT, 1);
        }
        self.seq += 1;
        let start = self.position;
        self.map[start + 4..start + needed].copy_from_slice(&self.scratch);
        if self.scratch.capacity() > SCRATCH_KEPT_BYTES {
            self.scratch = Vec::new();
        }
        if start + needed + 4 <= self.area.1 {
            put_u32(&mut self.map, start + needed, 0);
        }
        put_u32(&mut self.map, start, sealed_len);
        self.position = start + needed;
    }

    fn start_half(&mut self, half: usize) {
        let size = half_bytes(self.map.len());
        let start = RING_AT + half * size;
        put_u32(&mut self.map, start, 0);
        put_u32(&mut self.map, ACTIVE_AT, half);
        (self.area, self.position, self.half) = ((start, start + size), start, Some(half));
    }
}

fn put_u32(map: &mut [u8], at: usize, value: usize) {
    let value = u32::try_from(value).unwrap_or(u32::MAX);
    map[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn get_u32(bytes: &[u8], at: usize) -> usize {
    let raw = bytes.get(at..at + 4).and_then(|s| s.try_into().ok());
    raw.map_or(0, |raw| u32::from_le_bytes(raw) as usize)
}

/// Creates a new file that only the app user can read: mode 0600 in a 0700
/// directory on Unix, an owner-only ACL on Windows. The journal and the spool
/// use it.
pub(crate) fn create_private(path: &Path) -> std::io::Result<File> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path.parent().unwrap_or(Path::new(".")))?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // The ACL is set through this handle, so it needs `WRITE_DAC`.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, 0xC004_0000);
    let file = options.open(path)?;
    #[cfg(windows)]
    if let Err(error) = memory::owner_only(&file) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(file)
}

/// What a journal holds. The private fields are the state of its reading.
#[derive(Default)]
pub struct Recovered {
    pub meta: Meta,
    pub clean: bool,
    pub lossy: bool,
    pub startup: Option<Operation>,
    /// The last finished operations in the order they ended, startup
    /// excluded, within the prefix limits, so a full journal is read in
    /// bounded memory.
    pub(crate) finished: Ring,
    pub unfinished: Vec<Unfinished>,
    open: HashMap<OperationId, Open>,
    order: Vec<OperationId>,
    fatal: HashMap<Option<OperationId>, ErrorIdentity>,
    /// The request IDs to find, and what was found for each: the operation,
    /// the operations that ended before it, and why it is incomplete.
    want: HashSet<String>,
    found: Vec<(String, Found)>,
}

type Found = (Operation, Vec<Operation>, Option<String>);

/// An operation with no `end` record. Its outcome is a placeholder.
pub struct Unfinished {
    pub operation: Operation,
    pub incomplete: Option<String>,
    pub fatal: Option<ErrorIdentity>,
}

/// Why a journal cannot be read.
#[derive(Debug, PartialEq, Eq)]
pub enum Unreadable {
    NotAJournal(String),
    /// Its records are sealed with a key that this reader does not have: the
    /// key of another supervisor or process, which is gone.
    OtherKey,
}

/// Reads a journal file's bytes with `key`. Records after the first damaged
/// one in an area are ignored. A clean journal is not read further.
pub fn read(bytes: &[u8], key: Option<&JournalKey>) -> Result<Recovered, Unreadable> {
    let (meta, opener) = header(bytes, key)?;
    let mut state = Recovered {
        meta,
        clean: get_u32(bytes, STATE_AT) == CLEAN,
        lossy: get_u32(bytes, LOSSY_AT) != 0,
        ..Recovered::default()
    };
    if !state.clean {
        state.read(bytes, &opener);
    }
    state.finish();
    Ok(state)
}

/// The captures of the finished requests with these IDs that `reproit want`
/// asked for, while the journal still holds them, each made by `recorder`
/// with what ran before it. A first pass opens only the records and looks
/// for the IDs in begin and input records, so a journal that holds none is
/// never parsed.
pub fn find_requests(
    bytes: &[u8],
    key: &JournalKey,
    request_ids: &[String],
    recorder: &Recorder,
) -> Vec<(String, Capture)> {
    let Ok((_, opener)) = header(bytes, Some(key)) else {
        return Vec::new();
    };
    let finders: Vec<_> = (request_ids.iter())
        .map(|id| memchr::memmem::Finder::new(id.as_bytes()))
        .collect();
    let mut present = vec![false; finders.len()];
    for record in records(bytes, &opener) {
        let starts = [br#"{"t":"begin""#.as_slice(), br#"{"t":"input""#];
        if starts.iter().any(|start| record.starts_with(start)) {
            for (seen, finder) in present.iter_mut().zip(&finders) {
                *seen = *seen || finder.find(&record).is_some();
            }
        }
    }
    let wanted = request_ids.iter().zip(present).filter(|(_, seen)| *seen);
    let mut state = Recovered {
        want: wanted.map(|(id, _)| id.clone()).collect(),
        ..Recovered::default()
    };
    if state.want.is_empty() {
        return Vec::new();
    }
    state.read(bytes, &opener);
    let lossy = (get_u32(bytes, LOSSY_AT) != 0).then(|| "the journal was above its limit".into());
    let Some(startup) = state.startup else {
        return Vec::new();
    };
    let assemble = |(id, (target, earlier, incomplete)): (String, Found)| {
        let incomplete = incomplete.or_else(|| lossy.clone());
        let mut capture = recorder.assemble(startup.clone(), earlier, target, incomplete)?;
        capture.wanted = true;
        Some((id, capture))
    };
    state.found.into_iter().filter_map(assemble).collect()
}

/// The JSON text of every record that `key` opens, in the order they were
/// written. A support and test view: a journal is at most
/// `JOURNAL_MIB_MAX`, so the result is bounded.
pub fn record_texts(bytes: &[u8], key: &JournalKey) -> Result<Vec<String>, Unreadable> {
    let (_, opener) = header(bytes, Some(key))?;
    let text = |json: std::borrow::Cow<'_, [u8]>| String::from_utf8_lossy(&json).into_owned();
    Ok(records(bytes, &opener).map(text).collect())
}

/// The metadata of a journal and how its records open.
fn header(bytes: &[u8], key: Option<&JournalKey>) -> Result<(Meta, Opener), Unreadable> {
    let not_journal = || Unreadable::NotAJournal("not a journal file".into());
    if !sized(bytes.len() as u64) {
        return Err(not_journal());
    }
    let magic = &bytes[..MAGIC.len()];
    let opener = if magic == PLAIN_MAGIC {
        Opener::Plain
    } else if magic == MAGIC {
        let salt = &bytes[SALT_AT..SALT_AT + seal::SALT_BYTES];
        let check = &bytes[CHECK_AT..CHECK_AT + seal::CHECK_BYTES];
        let opened = key.and_then(|key| key.opens(salt, check));
        Opener::Sealed(opened.ok_or(Unreadable::OtherKey)?)
    } else {
        return Err(not_journal());
    };
    let meta_len = get_u32(bytes, META_AT).min(HEADER_BYTES - META_AT - 4);
    let meta = serde_json::from_slice(&bytes[META_AT + 4..META_AT + 4 + meta_len])
        .map_err(|e| Unreadable::NotAJournal(format!("bad journal metadata: {e}")))?;
    Ok((meta, opener))
}

/// The JSON of each record, in the order they were written: the startup
/// area, then the older ring half, then the active one. An area ends at its
/// first empty, torn, or damaged record.
fn records<'a>(
    bytes: &'a [u8],
    opener: &'a Opener,
) -> impl Iterator<Item = std::borrow::Cow<'a, [u8]>> {
    let (active, half) = (get_u32(bytes, ACTIVE_AT).min(1), half_bytes(bytes.len()));
    let ring_half = |index: usize| (RING_AT + index * half, half);
    let areas = [
        (HEADER_BYTES, STARTUP_BYTES),
        ring_half(1 - active),
        ring_half(active),
    ];
    areas.into_iter().flat_map(move |(start, size)| {
        let mut at = start;
        std::iter::from_fn(move || {
            let length = get_u32(bytes, at);
            let record = (bytes.get(at + 4..at + 4 + length))
                .filter(|_| length > 0 && at + 4 + length <= start + size)?;
            at += 4 + length;
            opener.open(record)
        })
    })
}

fn sized(len: u64) -> bool {
    (JOURNAL_MIN_BYTES..=u64::from(JOURNAL_MIB_MAX) << 20).contains(&len)
}

/// An operation with no `end` record yet, in the journal or in the buffer.
#[derive(Default)]
pub(crate) struct Open {
    pub name: String,
    pub parent: Option<OperationId>,
    pub input: Option<Input>,
    pub effects: Vec<Effect>,
    pub incomplete: Option<String>,
    /// `Span::start_us`, when the writer knew it.
    pub started_us: Option<u64>,
}

impl Recovered {
    /// Applies the records in the order they were written, until every
    /// wanted request is found.
    fn read(&mut self, bytes: &[u8], opener: &Opener) {
        for json in records(bytes, opener) {
            if let Ok(record) = serde_json::from_slice::<Record>(&json) {
                self.apply(record);
            }
            if !self.want.is_empty() && self.found.len() == self.want.len() {
                return;
            }
        }
    }

    fn apply(&mut self, record: Record) {
        match record {
            Record::Begin {
                id,
                name,
                parent,
                input,
                at_us,
            } => {
                let mut open = Open::new(name, parent, input_of(input));
                open.started_us = at_us;
                if self.open.insert(id.clone(), open).is_none() {
                    self.order.push(id);
                }
            }
            Record::Input { id, name, input } => {
                if let Some(open) = self.open.get_mut(&id) {
                    (open.name, open.input) = (name, input_of(input));
                }
            }
            Record::Effect { id, call, result } => {
                if let Some(open) = self.open.get_mut(&id) {
                    open.push(call, result, None);
                }
            }
            Record::Incomplete { id, reason } => {
                if let Some(open) = self.open.get_mut(&id) {
                    open.incomplete.get_or_insert(reason);
                }
            }
            Record::End {
                id,
                status,
                error,
                at_us,
            } => {
                let outcome = Outcome::undigested(status, vec![], Body::Empty, error);
                let end = (self.open.remove(&id)).and_then(|o| o.operation(id, outcome, at_us));
                let Some((op, incomplete)) = end else { return };
                if op.kind() == OperationKind::Startup {
                    self.startup = Some(op);
                    return;
                }
                let wanted = request_id(&op.input).filter(|id| self.want.contains(id));
                let new = |id: &String| !self.found.iter().any(|(found, _)| found == id);
                if let Some(id) = wanted.filter(new) {
                    let earlier = self.finished.clone().operations();
                    self.found.push((id, (op.clone(), earlier, incomplete)));
                }
                self.finished.push(op);
            }
            Record::Fatal { id, error } => {
                self.fatal.entry(id).or_insert(error);
            }
        }
    }

    fn finish(&mut self) {
        let pending = Outcome::undigested(500, vec![], Body::Empty, None);
        self.unfinished = (self.order.iter())
            .filter_map(|id| {
                let open = self.open.remove(id)?;
                let (operation, incomplete) = open.operation(id.clone(), pending.clone(), None)?;
                let fatal = self.fatal.get(&Some(id.clone())).cloned();
                Some(Unfinished {
                    operation,
                    incomplete,
                    fatal,
                })
            })
            .collect();
    }
}

impl Open {
    pub(crate) fn new(name: String, parent: Option<OperationId>, input: Option<Input>) -> Open {
        Open {
            name,
            parent,
            input,
            ..Open::default()
        }
    }

    /// Adds one finished call. Its position in completion order is its `seq`.
    pub(crate) fn push(&mut self, call: Call, result: Value, at_us: Option<u64>) {
        let seq = u32::try_from(self.effects.len()).unwrap_or(u32::MAX);
        let mut effect = Effect::unkeyed(seq, call, result);
        effect.at_us = at_us;
        self.effects.push(effect);
    }

    /// The finished operation, and why replay cannot reproduce it in full.
    pub(crate) fn operation(
        self,
        id: OperationId,
        outcome: Outcome,
        ended_us: Option<u64>,
    ) -> Option<(Operation, Option<String>)> {
        let span = (self.started_us.zip(ended_us))
            .map(|(start_us, end_us)| reproit_record::Span { start_us, end_us });
        let operation = Operation {
            id,
            name: self.name,
            parent: self.parent,
            input: self.input?,
            effects: self.effects,
            outcome,
            span,
        };
        Some((operation, self.incomplete))
    }
}

/// An input, with a Node.js raw HTTP body encoded as the engine stores it.
pub(crate) fn input_of(mut value: Value) -> Option<Input> {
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

/// The crash captures for the unfinished operations of `recovered`, except
/// `reported` ones, made by `recorder` with the revision and runtime of the
/// process that recorded them. When a fatal error names an operation, only
/// that one is captured: the others were stopped by it.
pub(crate) fn crash_captures(
    recovered: Recovered,
    source: CrashSource,
    kind: &CrashKind,
    peak_bytes: Option<u64>,
    reported: Option<&HashSet<OperationId>>,
    recorder: &Recorder,
) -> Vec<Capture> {
    let meta = recovered.meta;
    let Some(startup) = recovered.startup else {
        return Vec::new();
    };
    let mut candidates = recovered.unfinished;
    candidates.retain(|item| item.operation.kind() != OperationKind::Task);
    candidates.retain(|item| !reported.is_some_and(|r| r.contains(&item.operation.id)));
    let any_fatal = candidates.iter().any(|item| item.fatal.is_some());
    let earlier = recovered.finished.operations();
    let killed = matches!(kind, CrashKind::Signal { name } if name == "SIGKILL");
    let reason = if recovered.lossy {
        Some("the journal was above its limit")
    } else {
        (source == CrashSource::Crashed && killed)
            .then_some("the process was killed from outside (SIGKILL, not out of memory)")
    };
    // The error identity names how the process ended and the route. A fatal
    // error the process saw adds its frame and message.
    let error_type = match (source, kind) {
        (CrashSource::MemoryPressure, _) => "memory_pressure".to_owned(),
        (_, CrashKind::Signal { name }) => format!("crashed:{name}"),
        (_, CrashKind::ExitCode { code }) => format!("crashed:exit_{code}"),
        (_, CrashKind::OutOfMemory) => "crashed:out_of_memory".to_owned(),
        (_, CrashKind::Unknown) => "crashed".to_owned(),
    };
    let crash = Crash {
        source,
        kind: kind.clone(),
        memory_limit_bytes: meta.memory_limit_bytes,
        peak_memory_bytes: peak_bytes,
    };
    (candidates.into_iter())
        .filter(|item| !any_fatal || item.fatal.is_some())
        .take(UPLOAD_CAPTURES)
        .filter_map(|item| {
            let mut target = item.operation;
            let (frame, message) = item.fatal.map_or_else(Default::default, |fatal| {
                let message = format!("{}: {}", fatal.error_type, fatal.message);
                (fatal.frame, message)
            });
            let error = ErrorIdentity {
                error_type: error_type.clone(),
                frame,
                route: target.name.clone(),
                message,
            };
            target.outcome = Outcome::undigested(500, vec![], Body::Empty, Some(error));
            let incomplete = item.incomplete.or_else(|| reason.map(str::to_owned));
            let earlier = earlier.clone();
            let mut capture = recorder.assemble(startup.clone(), earlier, target, incomplete)?;
            capture.revision = Revision::try_from(meta.revision.clone()).ok()?;
            (capture.runtime, capture.sdk_version) =
                (meta.runtime.clone(), meta.sdk_version.clone());
            capture.crash = Some(crash.clone());
            Some(capture)
        })
        .collect()
}

/// The journals in `dir` that `key` opens, with their paths. With `ended`,
/// only those of processes that ended (it can lock them), and each one read
/// is deleted. Otherwise only live ones. An ended journal that `key` does not
/// open is deleted too, because its key is gone, but only after
/// `OTHER_KEY_GRACE`: another supervisor that shares the directory reads
/// its own journal first.
pub fn scan(dir: &Path, ended: bool, key: Option<&JournalKey>) -> Vec<(PathBuf, Recovered)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "journal"));
    paths.sort();
    paths.truncate(SCAN_FILES);
    let mut sealed_away = 0_usize;
    let mut read_one = |path: PathBuf| {
        let file = OpenOptions::new().read(true).write(true).open(&path).ok()?;
        (file.try_lock().is_ok() == ended).then_some(())?;
        // Mapped, not copied: near the cgroup memory limit a large heap
        // allocation can make the kernel kill the supervisor too.
        let recovered = memory::map_read(&file).ok().map(|map| read(&map, key));
        let other_key = matches!(recovered, Some(Err(Unreadable::OtherKey)));
        let age = file.metadata().and_then(|m| m.modified()).ok();
        let age = age.and_then(|modified| modified.elapsed().ok());
        sealed_away += usize::from(ended && other_key);
        if ended && (!other_key || age.is_some_and(|age| age >= OTHER_KEY_GRACE)) {
            // Deleted while the lock is held, so no other reader takes it too.
            let _ = std::fs::remove_file(&path);
        }
        Some((path, recovered?.ok()?))
    };
    let found = paths.into_iter().filter_map(&mut read_one).collect();
    if sealed_away > 0 {
        eprintln!(
            "reproit: {sealed_away} journal(s) of ended processes are sealed with a key that \
             this process does not have, so it does not report their unfinished operations"
        );
    }
    found
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    pub limit_bytes: Option<u64>,
    pub peak_bytes: Option<u64>,
}

/// Turns journals into crash captures and uploads them, through the sink
/// from `reproit.toml` (the same lookup as the SDKs).
pub struct CrashReporter {
    pub(crate) dir: PathBuf,
    pub(crate) recorder: Recorder,
    /// Operations reported for memory pressure, per live journal.
    pub(crate) reported: HashMap<PathBuf, HashSet<OperationId>>,
    /// Opens the journals of this supervisor or process.
    pub(crate) key: Option<JournalKey>,
}

impl CrashReporter {
    /// The reporter of `reproit run`, which reads the journals that `key`
    /// seals. The supervisor gives `key` to its child.
    pub fn from_environment(dir: &Path, key: JournalKey) -> Result<CrashReporter, String> {
        Ok(CrashReporter {
            dir: dir.to_path_buf(),
            // Journals carry their own revision.
            recorder: Recorder::configured("0000000", "", "")?,
            reported: HashMap::new(),
            key: Some(key),
        })
    }

    /// The process of each journal that can be locked ended as `kind`. Queues
    /// one `crashed` capture for each unfinished operation not reported for
    /// pressure, and deletes the journal. Returns the number queued.
    pub fn report_ended(&self, kind: &CrashKind, memory: Memory) -> usize {
        let mut queued = 0;
        // A clean journal gives no capture: it was not read past its header.
        for (path, mut recovered) in scan(&self.dir, true, self.key.as_ref()) {
            let limit = &mut recovered.meta.memory_limit_bytes;
            *limit = limit.or(memory.limit_bytes);
            let reported = self.reported.get(&path);
            let (source, peak) = (CrashSource::Crashed, memory.peak_bytes);
            let crashes = crash_captures(recovered, source, kind, peak, reported, &self.recorder);
            queued += self.recorder.submit_all(crashes);
        }
        queued
    }

    /// Memory use reached the threshold. Queues one `memory_pressure` capture
    /// for each unfinished operation of the live journals not reported yet.
    pub fn report_pressure(&mut self, memory: Memory) -> usize {
        let mut queued = 0;
        for (path, mut recovered) in scan(&self.dir, false, self.key.as_ref()) {
            recovered.meta.memory_limit_bytes = memory.limit_bytes;
            let reported = self.reported.entry(path).or_default();
            recovered
                .unfinished
                .retain(|item| reported.insert(item.operation.id.clone()));
            let (source, kind) = (CrashSource::MemoryPressure, &CrashKind::OutOfMemory);
            let (peak, recorder) = (memory.peak_bytes, &self.recorder);
            let crashes = crash_captures(recovered, source, kind, peak, None, recorder);
            queued += self.recorder.submit_all(crashes);
        }
        queued
    }

    /// Waits at most `limit` for the queued uploads, then spools the rest.
    pub fn finish(self, limit: Duration) {
        self.recorder.uploader().drain(limit);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use reproit_record::Replayability;
    use reproit_record::limits::{PREFIX_BYTES, PREFIX_OPERATIONS};

    use super::*;
    use crate::buffer::{RecordSettings, estimated_size};
    use crate::redact::Redactor;
    use crate::sink::{SPOOL_RETRY, Store, Uploader};
    use crate::test_support::http_input;
    use crate::test_support::keys;

    /// A recorder that makes crash captures with its own revision, which the
    /// journal's revision must replace.
    fn recorder(dir: &Path) -> Recorder {
        let settings = RecordSettings {
            revision: Revision::try_from("1234567".to_owned()).unwrap(),
            runtime: "other".into(),
            sdk_version: "9".into(),
            fault: None,
        };
        let uploader = Uploader::start(
            Store::Local(dir.join("sink")),
            dir.join("spool"),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        Recorder::new(
            settings,
            Redactor::new(reproit_record::config::Redact::default()),
            uploader,
        )
    }

    fn incomplete(capture: &Capture) -> Option<&str> {
        match &capture.replayability {
            Replayability::Incomplete { reason } => Some(reason),
            _ => None,
        }
    }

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

    /// A fixed key, so each test reads what it wrote.
    fn key() -> JournalKey {
        JournalKey::parse(&"11".repeat(32)).unwrap()
    }

    fn write(journal: &Journal, record: &Record) {
        journal.write_json(&serde_json::to_vec(record).unwrap());
    }

    fn id(text: &str) -> OperationId {
        OperationId::try_from(text.to_owned()).unwrap()
    }

    fn begin(journal: &Journal, operation: &OperationId, input: &Input) {
        write(
            journal,
            &Record::Begin {
                id: operation.clone(),
                name: "GET /x".into(),
                parent: None,
                input: serde_json::to_value(input).unwrap(),
                at_us: Some(1),
            },
        );
    }

    fn end(journal: &Journal, operation: &OperationId) {
        write(
            journal,
            &Record::End {
                id: operation.clone(),
                status: 200,
                error: None,
                at_us: Some(2),
            },
        );
    }

    /// A journal with startup done, `h0` finished, and `h1` open with one
    /// effect.
    fn sample(dir: &Path) -> Journal {
        let journal = Journal::create(dir, &meta(), 32 << 20, &key()).unwrap();
        let startup = OperationId::startup();
        begin(&journal, &startup, &Input::Startup {});
        end(&journal, &startup);
        journal.end_startup();
        let input = http_input("GET", "/x", Value::Null);
        begin(&journal, &id("h0"), &input);
        end(&journal, &id("h0"));
        begin(&journal, &id("h1"), &input);
        write(
            &journal,
            &Record::Effect {
                id: id("h1"),
                call: Call::Clock {
                    source: "wall".into(),
                },
                result: json!({"ok": 5}),
            },
        );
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
        let recovered = read(&bytes, Some(&key())).unwrap();
        assert_eq!(recovered.meta, meta());
        assert!(!recovered.clean && !recovered.lossy);
        assert_eq!(recovered.finished.ops.len(), 1);
        assert_eq!(recovered.unfinished.len(), 1);
        assert_eq!(recovered.unfinished[0].operation.effects.len(), 1);
        let kind = CrashKind::Signal {
            name: "SIGSEGV".into(),
        };
        let recorder = recorder(&dir.path().join("r"));
        let captures = crash_captures(
            recovered,
            CrashSource::Crashed,
            &kind,
            Some(9),
            None,
            &recorder,
        );
        assert_eq!(captures.len(), 1);
        let error = captures[0].target.outcome.error.clone().unwrap();
        assert_eq!(error.error_type, "crashed:SIGSEGV");
        assert_eq!(error.route, "GET /x");
        assert_eq!(captures[0].prefix.len(), 1);
        let crash = captures[0].crash.as_ref().unwrap();
        assert_eq!(crash.memory_limit_bytes, Some(256 << 20));
        assert_eq!(crash.peak_memory_bytes, Some(9));
        assert_eq!(captures[0].revision.as_str(), "abcdef0");
        assert_eq!(captures[0].runtime, "rust");
        assert_eq!(captures[0].sdk_version, "0");
        assert!(incomplete(&captures[0]).is_none());
        journal.mark_clean();
        assert!(
            read(&contents(&only_file(dir.path())), Some(&key()))
                .unwrap()
                .clean
        );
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
        assert_eq!(read(&bytes, Some(&key())).unwrap().unfinished.len(), 2);
        write(
            &journal,
            &Record::Fatal {
                id: Some(id("h2")),
                error: error.clone(),
            },
        );
        let bytes = contents(&only_file(dir.path()));
        let kind = CrashKind::Signal {
            name: "SIGKILL".into(),
        };
        let recorder = recorder(&dir.path().join("r"));
        let captures = crash_captures(
            read(&bytes, Some(&key())).unwrap(),
            CrashSource::Crashed,
            &kind,
            None,
            None,
            &recorder,
        );
        assert_eq!(captures.len(), 1);
        assert_eq!(captures[0].target.id.as_str(), "h2");
        assert_eq!(
            captures[0].target.outcome.error.as_ref().unwrap().frame,
            "src/routes.rs:9"
        );
        assert!(
            incomplete(&captures[0])
                .unwrap()
                .contains("killed from outside")
        );
        let skipped = crash_captures(
            read(&bytes, Some(&key())).unwrap(),
            CrashSource::Crashed,
            &CrashKind::Unknown,
            None,
            Some(&HashSet::from([id("h2")])),
            &recorder,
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
        let recovered = read(&bytes, Some(&key())).unwrap();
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
        let half = half_bytes(bytes.len());
        put_u32(&mut bytes, position, half);
        assert_eq!(read(&bytes, Some(&key())).unwrap().unfinished.len(), 2);
    }

    #[test]
    fn the_journal_size_holds_at_and_beyond_its_bounds() {
        use reproit_record::limits::{JOURNAL_MIB, JOURNAL_MIB_MIN};
        const MIB: u64 = 1 << 20;
        let bytes = |mib: u32| usize::try_from(u64::from(mib) * MIB).unwrap();
        assert_eq!(JOURNAL_MIB, 256);
        assert_eq!(size_for(None, JOURNAL_MIB), 256 << 20);
        // `[capture] journal_mib` at its bounds. Config rejects values beyond
        // them, and the size rule still holds the maximum.
        assert_eq!(size_for(None, JOURNAL_MIB_MIN), bytes(64));
        assert_eq!(size_for(None, JOURNAL_MIB_MAX), bytes(16_384));
        assert_eq!(size_for(None, JOURNAL_MIB_MAX + 1), bytes(16_384));
        // At most an eighth of the cgroup memory limit.
        let configured = u64::from(JOURNAL_MIB_MAX) * MIB;
        assert_eq!(
            size_for(Some(8 * configured), JOURNAL_MIB_MAX),
            bytes(16_384)
        );
        assert_eq!(
            size_for(Some(8 * configured - 8), JOURNAL_MIB_MAX),
            bytes(16_384) - 1
        );
        assert_eq!(size_for(Some(8 * 256 * MIB + 8), JOURNAL_MIB), 256 << 20);
        assert_eq!(size_for(Some(256 << 20), 1024), 32 << 20);
        // And at least the minimum.
        assert_eq!(size_for(Some(8 * JOURNAL_MIN_BYTES), 64), 8 << 20);
        assert_eq!(size_for(Some(8 * JOURNAL_MIN_BYTES - 8), 64), 8 << 20);
        assert!(sized(JOURNAL_MIN_BYTES) && !sized(JOURNAL_MIN_BYTES - 1));
        assert!(sized(configured) && !sized(configured + 1));
        let journal = |len: usize| {
            let mut bytes = vec![0; len];
            bytes[..PLAIN_MAGIC.len()].copy_from_slice(PLAIN_MAGIC);
            put_u32(&mut bytes, META_AT, 2);
            bytes[META_AT + 4..META_AT + 6].copy_from_slice(b"{}");
            match header(&bytes, None) {
                Err(Unreadable::NotAJournal(error)) => Err(error.contains("not a journal")),
                _ => Ok(()),
            }
        };
        // The metadata is not valid, so a size that passes gives Err(false).
        let min = usize::try_from(JOURNAL_MIN_BYTES).unwrap();
        assert_eq!(journal(min), Err(false));
        assert_eq!(journal(min - 1), Err(true));
    }

    #[test]
    fn the_journal_limit_holds_at_and_beyond_its_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::create(dir.path(), &meta(), 32 << 20, &key()).unwrap();
        let length = std::fs::metadata(only_file(dir.path())).unwrap().len();
        assert_eq!(length, 32 << 20);
        let half = journal.half_bytes();
        assert_eq!(half, half_bytes(32 << 20));
        // The startup area takes a record that fills it exactly.
        journal.write_json(&vec![b' '; STARTUP_BYTES - 4 - OVERHEAD]);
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
        let journal = Journal::create(&dir.path().join("b"), &meta(), 32 << 20, &key()).unwrap();
        journal.end_startup();
        journal.write_json(&vec![b' '; half - 4 - OVERHEAD]);
        journal.write_json(&vec![b' '; half - 3 - OVERHEAD]);
        let path = only_file(&dir.path().join("b"));
        let bytes = contents(&path);
        assert_eq!(get_u32(&bytes, HEADER_BYTES + STARTUP_BYTES), half - 4);
        assert_eq!(get_u32(&bytes, LOSSY_AT), 1);
    }

    #[test]
    fn the_ring_keeps_the_older_half_and_drops_older_records() {
        let dir = tempfile::tempdir().unwrap();
        let journal = sample(dir.path());
        let pad = "x".repeat(40_000);
        let request = |index: usize| {
            let mut input = http_input("GET", "/x", json!({"pad": pad}));
            if let Input::Http { headers, .. } = &mut input {
                headers.push(("x-request-id".into(), format!("req-{index}-end")));
            }
            input
        };
        // Fill well past two halves: the first operations are overwritten.
        let count = 2 + 3 * journal.half_bytes() / 40_000;
        for index in 2..count {
            let operation = id(&format!("h{index}"));
            begin(&journal, &operation, &request(index));
            end(&journal, &operation);
        }
        let bytes = contents(&only_file(dir.path()));
        let recovered = read(&bytes, Some(&key())).unwrap();
        assert!(recovered.startup.is_some(), "startup is never overwritten");
        assert_eq!(recovered.finished.ops.len(), PREFIX_OPERATIONS);
        let last = format!("h{}", count - 1);
        assert_eq!(recovered.finished.ops.back().unwrap().0.id.as_str(), last);
        assert!(!recovered.lossy);
        // A request in the ring is found with what ran before it. One that
        // left the ring is not.
        let recorder = recorder(&dir.path().join("r"));
        let find = |id: &str| {
            let found = find_requests(&bytes, &key(), &[id.to_owned()], &recorder);
            found.into_iter().next().map(|(_, capture)| capture)
        };
        let wanted = find(&format!("req-{}-end", count - 2)).unwrap();
        assert!(wanted.wanted);
        assert_eq!(wanted.target.id.as_str(), format!("h{}", count - 2));
        assert_eq!(
            wanted.prefix.last().unwrap().id.as_str(),
            format!("h{}", count - 3)
        );
        assert_eq!(wanted.startup.id.as_str(), "startup");
        assert!(find("req-2-end").is_none());
        assert!(find("req-unknown").is_none());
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
            span: None,
        };
        let size = estimated_size(&operation(10));
        let fit = PREFIX_BYTES / size;
        assert!(fit < PREFIX_OPERATIONS, "the byte limit must bind first");
        let mut ring = Ring::default();
        (10..60).for_each(|index| ring.push(operation(index)));
        let kept = ring.operations();
        let total: usize = kept.iter().map(estimated_size).sum();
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
            scan(dir.path(), true, Some(&key())).is_empty(),
            "a live journal is locked"
        );
        assert_eq!(scan(dir.path(), false, Some(&key())).len(), 1);
        drop(journal);
        let ended = scan(dir.path(), true, Some(&key()));
        assert_eq!(ended.len(), 1);
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }
}
