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

mod frame;
pub mod seal;
pub mod sealed_crash;

pub(crate) use self::frame::SUBJECT_BYTES;
use self::seal::{JournalKey, OVERHEAD, Opener, RecordKey};
use crate::sink::seal::{PUBLIC_KEY, Seal};

/// Journals read in one scan of the directory.
const SCAN_FILES: usize = 64;
/// A journal with sealed records and clear frames. Journals from before
/// decision 176 have `PLAIN_MAGIC` and plain JSON records, and are still
/// read.
const MAGIC: &[u8; 8] = b"RPITJNL2";
const PLAIN_MAGIC: &[u8; 8] = b"RPITJNL1";
pub const STATE_AT: usize = 8;
pub const ACTIVE_AT: usize = 12;
pub const LOSSY_AT: usize = 16;
const SALT_AT: usize = 20;
const CHECK_AT: usize = SALT_AT + seal::SALT_BYTES;
const META_AT: usize = 64;
/// The record key sealed to `[sink] public_key`: its length, then its bytes.
const WRAPPED_AT: usize = 1024;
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
        /// A request that was not sampled (`[record] sample`). Its record has
        /// only the ID and the method, and its effects are not recorded.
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
    /// The last ID that needed a digest as its token, and the token. The
    /// records of one job come together, so one HMAC serves them all.
    last_digest: (String, String),
}

impl Journal {
    /// Creates a journal whose records are sealed with `key`. With `seal`,
    /// the header also holds the record key sealed to it, so the holder of
    /// the private key can open the records when `key` is gone.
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
        map[..MAGIC.len()].copy_from_slice(MAGIC);
        let area = (HEADER_BYTES, HEADER_BYTES + STARTUP_BYTES);
        let writer = Writer {
            map,
            area,
            position: area.0,
            half: None,
            record_key: new.key,
            seq: 0,
            scratch: Vec::new(),
            last_digest: (String::new(), String::new()),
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
        self.write_record(json, &[]);
    }

    /// `write_json`, with the subject masks the record holds, which its
    /// frame keeps in clear for the subject index.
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
    fn append(&mut self, json: &[u8], subjects: &[[u8; SUBJECT_BYTES]]) {
        // Sealed outside the map, so the plain JSON never reaches a page
        // that the kernel can write to disk.
        let (kind, id) = frame::kind_and_id(json);
        let token = match id.as_deref() {
            None => "",
            Some(id) if frame::generated_id(id) => id,
            Some(id) => {
                if self.last_digest.0 != id {
                    let token = self.record_key.token(id).into_owned();
                    self.last_digest = (id.to_owned(), token);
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
    let meta = meta_of(bytes)?;
    if bytes.starts_with(PLAIN_MAGIC) {
        return Ok((meta, Opener::Plain));
    }
    let salt = &bytes[SALT_AT..SALT_AT + seal::SALT_BYTES];
    let check = &bytes[CHECK_AT..CHECK_AT + seal::CHECK_BYTES];
    let opened = key.and_then(|key| key.opens(salt, check));
    Ok((meta, Opener::Sealed(opened.ok_or(Unreadable::OtherKey)?)))
}

/// The metadata of a journal, which needs no key.
fn meta_of(bytes: &[u8]) -> Result<Meta, Unreadable> {
    let not_journal = || Unreadable::NotAJournal("not a journal file".into());
    if !sized(bytes.len() as u64) {
        return Err(not_journal());
    }
    let end = match &bytes[..MAGIC.len()] {
        magic if magic == PLAIN_MAGIC => HEADER_BYTES,
        magic if magic == MAGIC => WRAPPED_AT,
        _ => return Err(not_journal()),
    };
    let meta_len = get_u32(bytes, META_AT).min(end - META_AT - 4);
    serde_json::from_slice(&bytes[META_AT + 4..META_AT + 4 + meta_len])
        .map_err(|e| Unreadable::NotAJournal(format!("bad journal metadata: {e}")))
}

/// The record key sealed to `[sink] public_key`, when the journal has one.
fn wrapped_of(bytes: &[u8]) -> Option<&[u8]> {
    if !bytes.starts_with(MAGIC) {
        return None;
    }
    let len = get_u32(bytes, WRAPPED_AT).min(HEADER_BYTES - WRAPPED_AT - 4);
    Some(&bytes[WRAPPED_AT + 4..WRAPPED_AT + 4 + len]).filter(|wrapped| !wrapped.is_empty())
}

/// The JSON of each record, in the order they were written: the startup
/// area, then the older ring half, then the active one. An area ends at its
/// first empty, torn, or damaged record.
fn records<'a>(
    bytes: &'a [u8],
    opener: &'a Opener,
) -> impl Iterator<Item = std::borrow::Cow<'a, [u8]>> {
    areas(bytes).flat_map(move |area| area.map_while(|record| opener.open(record)))
}

/// The records of each area as they are on disk, in the order of `records`.
/// An area ends at its first empty or torn record. A damaged record is
/// found only when it is opened.
fn areas(bytes: &[u8]) -> impl Iterator<Item = impl Iterator<Item = &[u8]>> {
    let (active, half) = (get_u32(bytes, ACTIVE_AT).min(1), half_bytes(bytes.len()));
    let ring_half = |index: usize| (RING_AT + index * half, half);
    let areas = [
        (HEADER_BYTES, STARTUP_BYTES),
        ring_half(1 - active),
        ring_half(active),
    ];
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
    pub incomplete: Option<String>,
    /// `Span::start_us`, when the writer knew it.
    pub started_us: Option<u64>,
    /// A request that was not sampled: only a crash during it is captured.
    pub unsampled: bool,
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
                unsampled,
            } => {
                let mut open = Open::new(name, parent, input_of(input));
                (open.started_us, open.unsampled) = (at_us, unsampled);
                if unsampled {
                    open.incomplete = Some(crate::sample::NOT_SAMPLED.to_owned());
                }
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
                // A request that was not sampled has nothing to replay in a prefix.
                let open = self.open.remove(&id).filter(|open| !open.unsampled);
                let end = open.and_then(|o| o.operation(id, outcome, at_us));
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
    let how = (source, kind, peak_bytes, reported);
    crash_captures_with(recovered, how, &|startup, earlier, target, incomplete| {
        recorder.assemble(startup, earlier, target, incomplete)
    })
}

/// Makes a capture from the startup, the operations before the target, the
/// target, and why it is incomplete.
pub(crate) type Assemble<'a> =
    dyn Fn(Operation, Vec<Operation>, Operation, Option<String>) -> Option<Capture> + 'a;

/// How a process ended, as `crash_captures` takes it.
pub(crate) type HowEnded<'a> = (
    CrashSource,
    &'a CrashKind,
    Option<u64>,
    Option<&'a HashSet<OperationId>>,
);

/// `crash_captures` with any `assemble`. A sealed crash object is opened
/// with no recorder (`sealed_crash`).
pub(crate) fn crash_captures_with(
    recovered: Recovered,
    (source, kind, peak_bytes, reported): HowEnded<'_>,
    assemble: &Assemble<'_>,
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
            let mut capture = assemble(startup.clone(), earlier, target, incomplete)?;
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
/// is deleted. Otherwise only live ones. See `scan_with` for an ended
/// journal that `key` does not open.
pub fn scan(dir: &Path, ended: bool, key: Option<&JournalKey>) -> Vec<(PathBuf, Recovered)> {
    scan_with(dir, ended, key, &mut |_| false)
}

/// `scan`, where `sealed_away` gets the bytes of each ended journal that
/// `key` does not open, because its key is gone. It returns true when it
/// reported the journal's crashes. The journal is deleted after it, so no
/// other reader reports them again.
pub(crate) fn scan_with(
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
        // allocation can make the kernel kill the supervisor too.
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
    /// pressure, and deletes the journal. A journal whose key is gone gives
    /// one sealed crash object for each instead (`sealed_crash`), which the
    /// CLI opens. Returns the number queued.
    pub fn report_ended(&self, kind: &CrashKind, memory: Memory) -> usize {
        let mut sealed = 0;
        let mut sealed_away = |bytes: &[u8]| {
            let Some(objects) = sealed_crash::objects(bytes, &self.recorder) else {
                return false;
            };
            let uploader = self.recorder.uploader();
            sealed += (objects.into_iter())
                .filter(|(name, json)| uploader.submit(name.clone(), json))
                .count();
            true
        };
        let mut queued = 0;
        // A clean journal gives no capture: it was not read past its header.
        for (path, mut recovered) in scan_with(&self.dir, true, self.key.as_ref(), &mut sealed_away)
        {
            let limit = &mut recovered.meta.memory_limit_bytes;
            *limit = limit.or(memory.limit_bytes);
            let reported = self.reported.get(&path);
            let (source, peak) = (CrashSource::Crashed, memory.peak_bytes);
            let crashes = crash_captures(recovered, source, kind, peak, reported, &self.recorder);
            queued += self.recorder.submit_all(crashes);
        }
        queued + sealed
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
mod tests;
