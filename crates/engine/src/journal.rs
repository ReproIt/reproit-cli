//! The crash journal: open and recent operations in a memory-mapped file, so
//! they outlive a crash, also `SIGKILL`. A later reader turns each operation
//! with no `end` record into a crash capture (decisions 48 to 51). Records are
//! redacted, then sealed (`seal`, decision 176).

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use memmap2::MmapMut;
use reproit_record::limits::{
    BODY_BYTES, EFFECTS_PER_OPERATION, JOURNAL_MIB_MAX, JOURNAL_MIN_BYTES, UPLOAD_CAPTURES,
};
use reproit_record::outcome::CANCELLED;
use reproit_record::{
    Body, Call, Capture, CaptureId, Crash, CrashKind, CrashSource, Effect, End, ErrorIdentity,
    Input, Label, Operation, OperationId, OperationKind, Outcome, Revision,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::buffer::{RecordSettings, Ring, assemble_capture};
use crate::memory;

mod frame;
mod reporter;
pub mod seal;
pub mod sealed_crash;

pub(crate) use self::frame::SUBJECT_BYTES;
pub use self::reporter::{CrashReporter, Ended};
use self::seal::{JournalKey, OVERHEAD, RecordKey};
use crate::sink::seal::{PUBLIC_KEY, Seal};

const SCAN_FILES: usize = 64;
/// Sealed records with clear frames. A file without it is not a journal: it
/// is not read, and an ended one is deleted.
const MAGIC: &[u8; 8] = b"RPITJNL2";
pub const STATE_AT: usize = 8;
pub const ACTIVE_AT: usize = 12;
pub const LOSSY_AT: usize = 16;
const SALT_AT: usize = 20;
/// The wall clock in ms, which the disk thread writes every `ALIVE_EVERY`, so
/// a reader knows when a killed process last ran (decision 240).
pub const ALIVE_AT: usize = 56;
const CHECK_AT: usize = SALT_AT + seal::SALT_BYTES;
const META_AT: usize = 64;
/// The record key sealed to `[sink] public_key`: its length, then its bytes.
const WRAPPED_AT: usize = 1024;
pub const HEADER_BYTES: usize = 4096;
pub const STARTUP_BYTES: usize = 1024 * 1024;
pub const RING_AT: usize = HEADER_BYTES + STARTUP_BYTES;
pub const CLEAN: usize = 1;
const SCRATCH_KEPT_BYTES: usize = 1024 * 1024;

/// `[capture] journal_mib`, or an eighth of the cgroup memory limit when that
/// is smaller. Written pages count as cgroup memory, so a full journal must
/// not bring the container near its limit (decision 84).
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
    let set = std::env::var_os("REPROIT_JOURNAL_DIR").filter(|value| !value.is_empty());
    set.map_or_else(|| PathBuf::from(".reproit").join("journal"), PathBuf::from)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub revision: String,
    pub runtime: String,
    pub sdk_version: String,
    pub pid: u32,
    pub started_at_ms: u64,
    pub memory_limit_bytes: Option<u64>,
}

/// One journal record. The Node.js SDK writes the same JSON, with an HTTP
/// body as `{raw: <base64>, content_type}`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Record {
    Begin {
        id: OperationId,
        name: String,
        parent: Option<OperationId>,
        input: Value,
        /// Journals written before step 12 have none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_us: Option<u64>,
        /// Not sampled (`[record] sample`): only the ID and the method.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unsampled: bool,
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
        /// When the call finished, on the clock of `Span` (decision 283).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_us: Option<u64>,
    },
    /// A database, HTTP, cache, or timer call started. Its effect record ends it.
    Pending {
        id: OperationId,
        call: Call,
        at_ms: u64,
    },
    /// A call with a pending record ended with no effect: a timer cleared
    /// before it fired, a pool wait that failed, or a call that the app
    /// dropped. A capture holds no effect for it either (decision 283).
    Settled {
        id: OperationId,
        call: Call,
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
    Fatal {
        id: Option<OperationId>,
        error: ErrorIdentity,
    },
    /// Reported for memory pressure, so a later crash does not report it again.
    Pressure {
        id: OperationId,
    },
}

impl Record {
    pub(crate) fn end(id: &OperationId, outcome: &Outcome, at_us: Option<u64>) -> Record {
        let (id, status, error) = (id.clone(), outcome.status, outcome.error.clone());
        Record::End {
            id,
            status,
            error,
            at_us,
        }
    }
}

/// An effect record from references: cloning the result of every hooked call
/// costs more than writing it.
pub fn effect_json(
    id: &OperationId,
    call: &Call,
    result: &Value,
    at_us: Option<u64>,
) -> Option<String> {
    let (id, call, result) = (to_json(id)?, to_json(call)?, to_json(result)?);
    let at = (at_us.map(|at_us| format!(r#","at_us":{at_us}"#))).unwrap_or_default();
    let json = format!(r#"{{"t":"effect","id":{id},"call":{call},"result":{result}{at}}}"#);
    Some(json)
}

/// A pending record from references, as `effect_json`.
pub fn pending_json(id: &OperationId, call: &Call, at_ms: u64) -> Option<String> {
    let (id, call) = (to_json(id)?, to_json(call)?);
    let json = format!(r#"{{"t":"pending","id":{id},"call":{call},"at_ms":{at_ms}}}"#);
    Some(json)
}

/// A settled record from references, as `effect_json`.
pub fn settled_json(id: &OperationId, call: &Call) -> Option<String> {
    let (id, call) = (to_json(id)?, to_json(call)?);
    Some(format!(r#"{{"t":"settled","id":{id},"call":{call}}}"#))
}

fn to_json(value: &(impl Serialize + ?Sized)) -> Option<String> {
    serde_json::to_string(value).ok()
}

pub struct Journal {
    writer: Mutex<Writer>,
    /// Holds the lock until the process ends.
    file: File,
    path: PathBuf,
}

struct Writer {
    map: MmapMut,
    /// The start and end of the area being written.
    area: (usize, usize),
    position: usize,
    half: Option<usize>,
    record_key: RecordKey,
    /// The next nonce. Only this writer seals, under the lock, so no nonce
    /// is used twice.
    seq: u64,
    scratch: Vec<u8>,
    /// The records of one job come together, so one HMAC token serves them.
    last_digest: (String, String),
}

impl Journal {
    /// With `seal`, the header also holds the record key sealed to it, so the
    /// private key opens the records when `key` is gone.
    pub fn create(
        dir: &Path,
        meta: &Meta,
        bytes: usize,
        key: &JournalKey,
        seal: Option<&Seal>,
    ) -> std::io::Result<Journal> {
        let new = key.new_journal(seal)?;
        let wrapped = new.wrapped.unwrap_or_default();
        let header = |len: usize, at: usize, end: usize| at + 4 + len <= end;
        let meta_json = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
        if !header(meta_json.len(), META_AT, WRAPPED_AT) {
            return Err(std::io::Error::other("journal metadata is too large"));
        }
        if !header(wrapped.len(), WRAPPED_AT, HEADER_BYTES) {
            return Err(std::io::Error::other("the sealed record key is too large"));
        }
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
        for (at, bytes) in [(META_AT, &meta_json), (WRAPPED_AT, &wrapped)] {
            map[at + 4..at + 4 + bytes.len()].copy_from_slice(bytes);
            put_u32(&mut map, at, bytes.len());
        }
        map[SALT_AT..SALT_AT + new.salt.len()].copy_from_slice(&new.salt);
        map[CHECK_AT..CHECK_AT + new.check.len()].copy_from_slice(&new.check);
        map[ALIVE_AT..ALIVE_AT + 8].copy_from_slice(&crate::buffer::now_ms().to_le_bytes());
        map[..MAGIC.len()].copy_from_slice(MAGIC);
        let area = (HEADER_BYTES, HEADER_BYTES + STARTUP_BYTES);
        let writer = Mutex::new(Writer {
            map,
            area,
            position: area.0,
            half: None,
            record_key: new.key,
            seq: 0,
            scratch: Vec::new(),
            last_digest: (String::new(), String::new()),
        });
        Ok(Journal { writer, file, path })
    }

    /// The mapping stays valid, so a late write still has memory to go to
    /// (on Windows the file goes when the process ends).
    pub fn delete(&self) -> std::io::Result<()> {
        std::fs::remove_file(&self.path)
    }

    /// Through the handle that holds the lock: on Windows the lock blocks
    /// reads through other handles.
    pub fn view(&self) -> std::io::Result<memmap2::Mmap> {
        memory::map_read(&self.file)
    }

    /// A record that does not fit is dropped, and the journal is marked lossy.
    pub fn write_json(&self, json: &[u8]) {
        self.write_record(json, &[]);
    }

    /// `subjects` are the subject masks of the record, kept in clear in its
    /// frame for the subject index.
    pub fn write_record(&self, json: &[u8], subjects: &[[u8; SUBJECT_BYTES]]) {
        if let Ok(mut writer) = self.writer.lock() {
            writer.append(json, subjects);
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

    pub fn mark_clean(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            put_u32(&mut writer.map, STATE_AT, CLEAN);
            let _ = writer.map.flush_async();
        }
    }

    /// Writes the time of now, so a reader of a killed process knows when it
    /// last ran.
    pub fn touch(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            let now = crate::buffer::now_ms().to_le_bytes();
            writer.map[ALIVE_AT..ALIVE_AT + 8].copy_from_slice(&now);
        }
    }
}

impl Writer {
    /// Writes the record, a zero length after it, then its length, so a
    /// reader never sees a partial record.
    fn append(&mut self, json: &[u8], subjects: &[[u8; SUBJECT_BYTES]]) {
        // Sealed outside the map, so plain JSON never reaches a page that the
        // kernel can write to disk.
        let (kind, id) = frame::kind_and_id(json);
        let token = match id.as_deref() {
            None => "",
            Some(id) if frame::generated_id(id) => id,
            Some(id) => {
                if self.last_digest.0 != id {
                    self.last_digest = (id.to_owned(), self.record_key.token(id).into_owned());
                }
                &self.last_digest.1
            }
        };
        self.scratch.clear();
        frame::write(&mut self.scratch, kind, token, subjects);
        let frame_len = self.scratch.len();
        let sealed_len = frame_len + OVERHEAD + json.len();
        let needed = 4 + sealed_len;
        if self.position + needed > self.area.1 {
            match self.half {
                Some(half) if needed <= half_bytes(self.map.len()) => self.start_half(1 - half),
                _ => return put_u32(&mut self.map, LOSSY_AT, 1),
            }
        }
        self.scratch.resize(frame_len + 8, 0);
        self.scratch.extend_from_slice(json);
        self.scratch.resize(sealed_len, 0);
        if !self.record_key.seal(self.seq, frame_len, &mut self.scratch) {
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

pub(crate) fn alive_ms(bytes: &[u8]) -> u64 {
    let raw = (bytes.get(ALIVE_AT..ALIVE_AT + 8)).and_then(|s| s.try_into().ok());
    raw.map_or(0, u64::from_le_bytes)
}

/// A new file that only the app user can read: mode 0600 in a 0700
/// directory on Unix, an owner-only ACL on Windows.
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
    /// When the process last ran, in wall clock ms (`ALIVE_AT`).
    pub alive_ms: u64,
    pub startup: Option<Operation>,
    /// The last finished operations within the prefix limits, so a full
    /// journal is read in bounded memory.
    pub(crate) finished: Ring,
    pub unfinished: Vec<Unfinished>,
    /// Operations in flight at the end that the process already reported for
    /// memory pressure. They give no crash capture here (decision 315).
    pub reported: usize,
    open: HashMap<OperationId, Open>,
    order: Vec<OperationId>,
    fatal: HashMap<Option<OperationId>, ErrorIdentity>,
    pressure: HashSet<OperationId>,
}

/// An operation with no `end` record. Its outcome is a placeholder.
pub struct Unfinished {
    pub operation: Operation,
    pub incomplete: Option<String>,
    pub fatal: Option<ErrorIdentity>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unreadable {
    NotAJournal(String),
    /// Sealed with the key of another process, which is gone.
    OtherKey,
}

/// Records after the first damaged one in an area are ignored. A clean
/// journal is not read past its header.
pub fn read(bytes: &[u8], key: Option<&JournalKey>) -> Result<Recovered, Unreadable> {
    let (meta, key) = header(bytes, key)?;
    let mut state = Recovered {
        meta,
        clean: get_u32(bytes, STATE_AT) == CLEAN,
        lossy: get_u32(bytes, LOSSY_AT) != 0,
        alive_ms: alive_ms(bytes),
        ..Recovered::default()
    };
    let parse = |json: Vec<u8>| serde_json::from_slice::<Record>(&json).ok();
    if !state.clean {
        for record in records(bytes, &key).filter_map(parse) {
            state.apply(record);
        }
    }
    state.finish();
    Ok(state)
}

/// The JSON text of every record that `key` opens, in write order. Bounded
/// by `JOURNAL_MIB_MAX`.
pub fn record_texts(bytes: &[u8], key: &JournalKey) -> Result<Vec<String>, Unreadable> {
    let (_, key) = header(bytes, Some(key))?;
    let text = |json: Vec<u8>| String::from_utf8_lossy(&json).into_owned();
    Ok(records(bytes, &key).map(text).collect())
}

fn header(bytes: &[u8], key: Option<&JournalKey>) -> Result<(Meta, RecordKey), Unreadable> {
    let meta = meta_of(bytes)?;
    let salt = &bytes[SALT_AT..SALT_AT + seal::SALT_BYTES];
    let check = &bytes[CHECK_AT..CHECK_AT + seal::CHECK_BYTES];
    let opened = key.and_then(|key| key.opens(salt, check));
    Ok((meta, opened.ok_or(Unreadable::OtherKey)?))
}

fn meta_of(bytes: &[u8]) -> Result<Meta, Unreadable> {
    let not_journal = || Unreadable::NotAJournal("not a journal file".into());
    if !sized(bytes.len() as u64) || !bytes.starts_with(MAGIC) {
        return Err(not_journal());
    }
    let meta_len = get_u32(bytes, META_AT).min(WRAPPED_AT - META_AT - 4);
    serde_json::from_slice(&bytes[META_AT + 4..META_AT + 4 + meta_len])
        .map_err(|e| Unreadable::NotAJournal(format!("bad journal metadata: {e}")))
}

/// Only for bytes that `meta_of` accepted: it checked the size and the magic.
fn wrapped_of(bytes: &[u8]) -> Option<&[u8]> {
    let len = get_u32(bytes, WRAPPED_AT).min(HEADER_BYTES - WRAPPED_AT - 4);
    Some(&bytes[WRAPPED_AT + 4..WRAPPED_AT + 4 + len]).filter(|wrapped| !wrapped.is_empty())
}

/// The JSON of each record in write order. An area ends at its first empty,
/// torn, or damaged record.
fn records<'a>(bytes: &'a [u8], key: &'a RecordKey) -> impl Iterator<Item = Vec<u8>> {
    areas(bytes).flat_map(move |area| area.map_while(|record| key.open(record)))
}

/// The raw records of the startup area, the older ring half, then the active
/// one. An area ends at its first empty or torn record.
fn areas(bytes: &[u8]) -> impl Iterator<Item = impl Iterator<Item = &[u8]>> {
    let (active, half) = (get_u32(bytes, ACTIVE_AT).min(1), half_bytes(bytes.len()));
    let ring_half = |index: usize| (RING_AT + index * half, half);
    let startup = (HEADER_BYTES, STARTUP_BYTES);
    let areas = [startup, ring_half(1 - active), ring_half(active)];
    areas.into_iter().map(move |(start, size)| {
        let mut at = start;
        std::iter::from_fn(move || {
            let length = get_u32(bytes, at);
            let record = (bytes.get(at + 4..at + 4 + length))
                .filter(|_| length > 0 && at + 4 + length <= start + size)?;
            at += 4 + length;
            Some(record)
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
    /// Calls with a pending record and no effect record yet, and when each started.
    pub pending: Vec<(Call, u64)>,
    /// Calls that the app dropped: the position of the next effect, the call,
    /// and how long it waited. Only a cancel keeps them (decision 303).
    pub dropped: Vec<(usize, Call, u64)>,
    pub incomplete: Option<String>,
    pub started_us: Option<u64>,
    /// Not sampled: only a crash during it is captured.
    pub unsampled: bool,
}

impl Recovered {
    fn apply(&mut self, record: Record) {
        match record {
            Record::Begin {
                id,
                name,
                parent,
                input,
                at_us,
                unsampled,
            } => {
                let mut open = Open::new(name, parent, input_of(input));
                (open.started_us, open.unsampled) = (at_us, unsampled);
                open.incomplete = unsampled.then(|| crate::sample::NOT_SAMPLED.to_owned());
                if self.open.insert(id.clone(), open).is_none() {
                    self.order.push(id);
                }
            }
            Record::Input { id, name, input } => {
                if let Some(open) = self.open.get_mut(&id) {
                    let mut input = input_of(input);
                    // The Node.js SDK journals the headers once, in the begin record.
                    if let (
                        Some(Input::Http { headers, .. }),
                        Some(Input::Http { headers: had, .. }),
                    ) = (&mut input, &mut open.input)
                        && headers.is_empty()
                    {
                        std::mem::swap(headers, had);
                    }
                    (open.name, open.input) = (name, input);
                }
            }
            Record::Pending { id, call, at_ms } => {
                if let Some(open) = self.open.get_mut(&id)
                    && open.pending.len() < EFFECTS_PER_OPERATION
                {
                    open.pending.push((call, at_ms));
                }
            }
            Record::Effect {
                id,
                call,
                result,
                at_us,
            } => {
                if let Some(open) = self.open.get_mut(&id) {
                    open.end_pending(&call);
                    open.push(call, result, at_us);
                } else {
                    self.push_late(&id, call, result, at_us);
                }
            }
            Record::Settled { id, call } => {
                if let Some(open) = self.open.get_mut(&id) {
                    open.end_pending(&call);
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
                // A cancelled request ended, but in no state that replay can
                // run again as a prefix (decision 303).
                let cancelled = error.as_ref().is_some_and(|e| e.error_type == CANCELLED);
                let outcome = Outcome::undigested(status, vec![], Body::Empty, error);
                // A request that was not sampled has nothing to replay in a prefix.
                let replays = |open: &Open| !open.unsampled && !cancelled;
                let open = self.open.remove(&id).filter(replays);
                match open.and_then(|o| o.operation(id, outcome, at_us)) {
                    Some((op, _)) if op.kind() == OperationKind::Startup => self.startup = Some(op),
                    Some((op, _)) => self.finished.push(op),
                    None => {}
                }
            }
            Record::Fatal { id, error } => {
                self.fatal.entry(id).or_insert(error);
            }
            Record::Pressure { id } => {
                self.pressure.insert(id);
            }
        }
    }

    /// An effect after the end record of its operation, such as the clock
    /// read of a log line after the response (trial 21). The Node.js SDK
    /// keeps it in the finished operation, so the journal keeps it too, and
    /// replay of the prefix finds it (decision 255).
    fn push_late(&mut self, id: &OperationId, call: Call, result: Value, at_us: Option<u64>) {
        let finished = self.finished.ops.iter_mut().rev().map(|(op, _)| op);
        let mut ops = self.startup.iter_mut().chain(finished);
        if let Some(op) = ops.find(|op| op.id == *id)
            && op.effects.len() < EFFECTS_PER_OPERATION
        {
            let seq = u32::try_from(op.effects.len()).unwrap_or(u32::MAX);
            op.effects.push(Effect::unkeyed(seq, call, result, at_us));
        }
    }

    fn finish(&mut self) {
        let pending = Outcome::undigested(500, vec![], Body::Empty, None);
        let task = |open: &Open| matches!(open.input, Some(Input::Task {}));
        let marked = (self.pressure.iter()).filter_map(|id| self.open.get(id));
        self.reported = marked.filter(|open| !task(open)).count();
        self.unfinished = (self.order.iter())
            .filter(|id| !self.pressure.contains(*id))
            .filter_map(|id| {
                let mut open = self.open.remove(id)?;
                open.incomplete = open.incomplete.or_else(|| unread_body(open.input.as_ref()));
                for (call, at_ms) in std::mem::take(&mut open.pending) {
                    open.push(call, Value::Null, None);
                    let waited_ms = self.alive_ms.saturating_sub(at_ms);
                    open.effects.last_mut()?.end = End::Missing { waited_ms };
                }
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
        self.effects.push(Effect::unkeyed(seq, call, result, at_us));
    }

    /// The call has a result: its pending record ends. Two calls of one kind
    /// can end in another order, and redaction can mask a call apart from its
    /// result, so an equal call goes first, then the first of the kind.
    fn end_pending(&mut self, call: &Call) {
        let kind = |(c, _): &(Call, u64)| c.kind() == call.kind();
        let equal = self.pending.iter().position(|(c, _)| c == call);
        if let Some(at) = equal.or_else(|| self.pending.iter().position(kind)) {
            self.pending.remove(at);
        }
    }

    /// The calls that the app dropped become effects with no end, in their
    /// places: the cancel of the operation dropped them (decision 303).
    pub(crate) fn keep_dropped(&mut self) {
        let dropped = std::mem::take(&mut self.dropped).into_iter();
        for (shift, (at, call, waited_ms)) in dropped.enumerate() {
            let at = (at + shift).min(self.effects.len());
            let mut effect = Effect::unkeyed(0, call, Value::Null, None);
            effect.end = End::Missing { waited_ms };
            self.effects.insert(at, effect);
        }
        for (seq, effect) in self.effects.iter_mut().enumerate() {
            effect.seq = u32::try_from(seq).unwrap_or(u32::MAX);
        }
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

/// A request that declared a body, with none in the journal, ended before
/// the SDK read its body. Replay cannot send that body (decision 327).
fn unread_body(input: Option<&Input>) -> Option<String> {
    let Some(Input::Http {
        headers,
        body: Body::Empty,
        ..
    }) = input
    else {
        return None;
    };
    let declared = |(name, value): &(String, String)| {
        name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("content-length") && value.trim() != "0"
    };
    let reason = "the process ended before the request body was read";
    headers.iter().any(declared).then(|| reason.to_owned())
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

/// Why the capture is made, the peak memory, and the operations already
/// reported for pressure.
pub(crate) type HowEnded<'a> = (CrashSource, Option<u64>, Option<&'a HashSet<OperationId>>);

/// The crash captures of the unfinished operations that `admit` takes (the
/// crash limit), with the revision and runtime of the recording process.
/// When a fatal error names an operation, only that one is captured: it
/// stopped the others. `id` names each capture.
pub(crate) fn crash_captures_with(
    recovered: Recovered,
    (source, peak_bytes, reported): HowEnded<'_>,
    id: &dyn Fn(Label) -> Option<CaptureId>,
    admit: &mut dyn FnMut(&ErrorIdentity) -> bool,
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
    let reason = (recovered.lossy).then_some("the journal was above its limit");
    // A next start cannot see how the process ended.
    let (kind, error_type) = match source {
        CrashSource::Crashed => (CrashKind::Unknown, "crashed:unknown"),
        CrashSource::MemoryPressure => (CrashKind::OutOfMemory, "memory_pressure"),
    };
    let crash = Crash {
        source,
        kind,
        memory_limit_bytes: meta.memory_limit_bytes,
        peak_memory_bytes: peak_bytes,
    };
    let revision = Revision::try_from(meta.revision).ok();
    let settings = revision.map(|revision| RecordSettings {
        revision,
        runtime: meta.runtime,
        sdk_version: meta.sdk_version,
        fault: None,
    });
    let identity =
        |i: &mut Unfinished| crash_identity(error_type, i.fatal.take(), &i.operation.name);
    (candidates.into_iter())
        .filter(|item| !any_fatal || item.fatal.is_some())
        .map(|mut item| (identity(&mut item), item))
        // Before the capture is made, so a refused one costs no memory.
        .filter(|(error, _)| admit(error))
        .take(UPLOAD_CAPTURES)
        .filter_map(|(error, item)| {
            let mut target = item.operation;
            target.outcome = Outcome::undigested(500, vec![], Body::Empty, Some(error));
            let incomplete = item.incomplete.or_else(|| reason.map(str::to_owned));
            let parts = (startup.clone(), earlier.clone(), target, incomplete);
            let mut capture = assemble_capture(settings.as_ref()?, id, parts)?;
            capture.crash = Some(crash.clone());
            Some(capture)
        })
        .collect()
}

/// The crash kind and the route. A fatal error adds its frame, function, and
/// message, so the group follows the function, as for failures.
fn crash_identity(error_type: &str, fatal: Option<ErrorIdentity>, route: &str) -> ErrorIdentity {
    let mut error = ErrorIdentity {
        error_type: error_type.to_owned(),
        route: route.to_owned(),
        ..ErrorIdentity::default()
    };
    if let Some(fatal) = fatal {
        error.message = format!("{}: {}", fatal.error_type, fatal.message);
        (error.frame, error.function) = (fatal.frame, fatal.function);
    }
    error
}

/// The journals in `dir` that `key` opens. With `ended`, only those of ended
/// processes (it can lock them), and each one read is deleted. Otherwise
/// only live ones. `sealed_away` gets each ended journal that `key` does not
/// open, and returns true when it reported its crashes.
pub(crate) fn scan(
    dir: &Path,
    ended: bool,
    key: Option<&JournalKey>,
    sealed_away: &mut dyn FnMut(&[u8]) -> bool,
) -> Vec<(PathBuf, Recovered)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
    paths.retain(|path| path.extension().is_some_and(|ext| ext == "journal"));
    paths.sort();
    paths.truncate(SCAN_FILES);
    let mut unreported = 0_usize;
    let mut read_one = |path: PathBuf| {
        let file = OpenOptions::new().read(true).write(true).open(&path).ok()?;
        (file.try_lock().is_ok() == ended).then_some(())?;
        // Mapped, not copied: near the cgroup memory limit a large heap
        // allocation can make the kernel kill the app.
        let map = memory::map_read(&file).ok();
        let recovered = map.as_ref().map(|map| read(map, key));
        if ended
            && let (Some(map), Some(Err(Unreadable::OtherKey))) = (&map, &recovered)
            && !sealed_away(map)
        {
            unreported += 1;
        }
        if ended {
            // Deleted while the lock is held, so no other reader takes it too.
            let _ = std::fs::remove_file(&path);
        }
        Some((path, recovered?.ok()?))
    };
    let found = paths.into_iter().filter_map(&mut read_one).collect();
    if unreported > 0 {
        eprintln!(
            "reproit: {unreported} journal(s) of ended processes are sealed with a key that is \
             gone, and they hold no record key for {PUBLIC_KEY}, so their unfinished operations \
             are not reported"
        );
    }
    found
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    pub limit_bytes: Option<u64>,
    pub peak_bytes: Option<u64>,
}

#[cfg(test)]
mod tests;
