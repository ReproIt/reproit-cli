//! The journal staging buffer of the Node.js SDK (decisions 232 and 258).
//!
//! The addon owns a fixed buffer in native memory and gives it to
//! JavaScript once, as an external `ArrayBuffer`. The SDK encodes each
//! journal record into it and publishes the record with an atomic store of
//! the end offset. Once per event loop turn the JavaScript thread copies the
//! published frames to a queue and empties the buffer. The journal thread
//! redacts and seals each queued record and writes it to the memory-mapped
//! journal, so the event loop does not wait for that work. A fatal record,
//! the exit, a fatal signal, and a memory pressure report write the queue
//! and the buffer at once. Plain JSON stays in this anonymous memory and in
//! the heap of the queue, and never reaches a file.
//!
//! Layout: word 0 (a `u32`) is the end of the published frames. Frames start
//! at `HEADER`. A frame is the `How` byte, the length of the JSON as a
//! little-endian `u32`, and the UTF-8 JSON.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use napi::bindgen_prelude::{ArrayBuffer, FromNapiValue};
use napi::{Env, Result, sys};
use napi_derive::napi;

/// Bytes of the buffer. A record of up to about 1.4 million characters fits
/// (the SDK reserves 3 bytes for each UTF-16 unit). A larger record goes to
/// the engine in a direct call. A fatal signal drains at most this much.
const STAGING_BYTES: usize = 4 << 20;
/// The header: the end offset, padded to 8 bytes.
const HEADER: u32 = 8;
/// The `How` byte and the length.
const FRAME: usize = 5;
/// The most bytes of frames that wait for the journal thread. When the
/// thread falls behind, the JavaScript thread writes the frames itself, so
/// the app slows down instead of using more memory.
const QUEUE_BYTES: usize = 8 << 20;
/// How long the journal thread waits after it writes, so the records of
/// several turns come in one wake. A wake for each turn cost about 15 us of
/// CPU per request in the Node.js CPU gate.
const WRITE_PAUSE: Duration = Duration::from_millis(2);

struct Staging {
    /// The start of `STAGING_BYTES` bytes that live until the process ends,
    /// as words, so the header is aligned.
    words: *mut u64,
    /// The offset of the first frame that is not in the journal or the queue
    /// yet. The lock also orders the drains of the JavaScript thread, the
    /// memory watch, and the fatal signal thread.
    drained: Mutex<usize>,
}

// SAFETY: `words` points to leaked memory. A thread reads only the frames
// below the published end, and JavaScript writes no byte below it until a
// reset, which holds the `drained` lock.
unsafe impl Send for Staging {}
unsafe impl Sync for Staging {}

static STAGING: OnceLock<Staging> = OnceLock::new();

/// Batches of frames that wait for the journal thread, oldest first.
struct Queue {
    batches: VecDeque<Vec<u8>>,
    bytes: usize,
    /// The journal thread waits for a batch: the next one wakes it.
    idle: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    batches: VecDeque::new(),
    bytes: 0,
    idle: false,
});
static QUEUED: Condvar = Condvar::new();
/// Held while frames are written, so they reach the journal in order. Lock
/// order: `drained`, then `WRITING`, then `QUEUE`.
static WRITING: Mutex<()> = Mutex::new(());
/// Whether the journal thread runs.
static WRITER: OnceLock<bool> = OnceLock::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Writes each frame of `frames` in order. A damaged frame ends the batch:
/// the rest cannot be read.
fn write_frames(frames: &[u8]) {
    let mut at = 0;
    while let Some(head) = frames.get(at..at + FRAME) {
        let length = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);
        let end = (at + FRAME).saturating_add(usize::try_from(length).unwrap_or(usize::MAX));
        let Some(json) = frames.get(at + FRAME..end) else {
            return;
        };
        crate::write_record(json, u32::from(head[0]));
        at = end;
    }
}

/// Writes the queued batches, oldest first. The caller holds `WRITING`.
fn write_queued() {
    let batches = {
        let mut queue = lock(&QUEUE);
        queue.bytes = 0;
        std::mem::take(&mut queue.batches)
    };
    for batch in batches {
        write_frames(&batch);
    }
}

/// Writes the queue under `WRITING`.
fn write_locked() {
    let _writing = lock(&WRITING);
    write_queued();
}

/// Starts the journal thread, once. It blocks the fatal signals, as the
/// drain thread of `fatal.rs` does: their handler waits for the journal.
fn start_writer() -> bool {
    *WRITER.get_or_init(|| {
        let thread = std::thread::Builder::new().name("reproit-journal".into());
        let spawned = thread.spawn(|| {
            #[cfg(unix)]
            crate::fatal::block_signals();
            #[cfg(target_os = "linux")]
            prefer_fast_cores();
            loop {
                let mut queue = lock(&QUEUE);
                while queue.batches.is_empty() {
                    queue.idle = true;
                    queue = QUEUED.wait(queue).unwrap_or_else(PoisonError::into_inner);
                }
                drop(queue);
                write_locked();
                std::thread::sleep(WRITE_PAUSE);
            }
        });
        spawned.is_ok()
    })
}

/// On a machine with fast and slow cores (the DGX), the journal thread runs
/// on the fastest cores that the process may use. The same redaction cost
/// about 15 us more CPU per request on a slow core in the Node.js CPU gate.
/// A machine with one kind of core, or a core with no frequency file, keeps
/// the mask as it is.
#[cfg(target_os = "linux")]
fn prefer_fast_cores() {
    let size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: an all-zero set is empty, and `sched_getaffinity` fills it.
    let mut allowed: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: `allowed` has `size` bytes. Thread 0 is this thread.
    if unsafe { libc::sched_getaffinity(0, size, &raw mut allowed) } != 0 {
        return;
    }
    let max_khz = |cpu: usize| {
        let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq");
        std::fs::read_to_string(path)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    let cpus = (0..usize::try_from(libc::CPU_SETSIZE).unwrap_or(0))
        // SAFETY: `cpu` is below `CPU_SETSIZE`.
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &allowed) })
        .map(|cpu| max_khz(cpu).map(|khz| (cpu, khz)))
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    let Some(fastest) = cpus.iter().map(|&(_, khz)| khz).max() else {
        return;
    };
    if cpus.iter().all(|&(_, khz)| khz == fastest) {
        return;
    }
    // SAFETY: as above.
    let mut fast: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for &(cpu, _) in cpus.iter().filter(|&&(_, khz)| khz == fastest) {
        // SAFETY: `cpu` is below `CPU_SETSIZE`.
        unsafe { libc::CPU_SET(cpu, &mut fast) };
    }
    // SAFETY: `fast` has `size` bytes. A failure keeps the mask.
    unsafe { libc::sched_setaffinity(0, size, &raw const fast) };
}

impl Staging {
    fn end(&self) -> &AtomicU32 {
        // SAFETY: `words` is aligned and the header holds the end word.
        unsafe { &*self.words.cast::<AtomicU32>() }
    }

    /// The published frames from `from` on.
    fn published(&self, from: usize) -> &[u8] {
        // Acquire: pairs with the `Atomics.store` of the SDK, so the bytes of
        // each published frame are visible here.
        let end = usize::try_from(self.end().load(Ordering::Acquire))
            .unwrap_or(0)
            .min(STAGING_BYTES);
        let from = from.min(end);
        // SAFETY: the bytes `from..end` are published and do not change
        // until a reset, which needs the `drained` lock that the caller holds.
        unsafe { std::slice::from_raw_parts(self.words.cast::<u8>().add(from), end - from) }
    }

    /// Only on the JavaScript thread: empties the buffer.
    fn reset(&self, drained: &mut usize) {
        *drained = HEADER as usize;
        self.end().store(HEADER, Ordering::Release);
    }

    /// The JavaScript thread, once per turn: moves the published frames to
    /// the journal thread and empties the buffer. When the queue is full or
    /// the thread does not run, it writes them itself.
    fn hand_off(&self) {
        let mut drained = lock(&self.drained);
        let frames = self.published(*drained);
        if !frames.is_empty() {
            let mut queue = lock(&QUEUE);
            if queue.bytes + frames.len() <= QUEUE_BYTES && start_writer() {
                queue.bytes += frames.len();
                queue.batches.push_back(frames.to_vec());
                if queue.idle {
                    queue.idle = false;
                    QUEUED.notify_one();
                }
            } else {
                drop(queue);
                let _writing = lock(&WRITING);
                write_queued();
                write_frames(frames);
            }
        }
        self.reset(&mut drained);
    }

    /// Writes the queue and each published frame that is not in the journal
    /// yet, in order. `reset` (only on the JavaScript thread) then empties
    /// the buffer.
    fn drain(&self, reset: bool) {
        let mut drained = lock(&self.drained);
        let _writing = lock(&WRITING);
        write_queued();
        let frames = self.published(*drained);
        *drained += frames.len();
        write_frames(frames);
        if reset {
            self.reset(&mut drained);
        }
    }
}

/// Writes the queue and the published records that are not in the journal
/// yet. Any thread may call it: a memory pressure report, a fatal signal,
/// and the shutdown drain do.
pub fn drain_published() {
    if let Some(staging) = STAGING.get() {
        staging.drain(false);
    }
}

/// Writes one record now, after the queued ones.
pub fn write_now(json: &[u8], how: u32) {
    let _writing = lock(&WRITING);
    write_queued();
    crate::write_record(json, how);
}

/// The staging buffer, once, or null when the runtime does not allow
/// external memory (the SDK then makes one addon call per record). The
/// buffer is not a `SharedArrayBuffer`: N-API cannot make one over native
/// memory in Node.js 22. `Atomics.store` works on an `ArrayBuffer` too and
/// gives the same sequentially consistent store (decision 232).
#[napi(ts_return_type = "ArrayBuffer | null")]
pub fn journal_buffer(env: &Env) -> Result<Option<ArrayBuffer<'_>>> {
    if STAGING.get().is_some() || crate::recorder().is_none() {
        return Ok(None);
    }
    // `u64` words give the 8-byte alignment of the header.
    let words = vec![0_u64; STAGING_BYTES / 8].into_boxed_slice();
    let words = Box::leak(words).as_mut_ptr();
    let mut value = std::ptr::null_mut();
    // SAFETY: the memory is leaked, so it outlives the ArrayBuffer, and no
    // finalizer frees it.
    let status = unsafe {
        sys::napi_create_external_arraybuffer(
            env.raw(),
            words.cast(),
            STAGING_BYTES,
            None,
            std::ptr::null_mut(),
            &raw mut value,
        )
    };
    if status != sys::Status::napi_ok {
        return Ok(None);
    }
    let staging = Staging {
        words,
        drained: Mutex::new(HEADER as usize),
    };
    staging.end().store(HEADER, Ordering::Release);
    if STAGING.set(staging).is_err() {
        return Ok(None);
    }
    #[cfg(unix)]
    crate::fatal::install();
    // SAFETY: `value` is the ArrayBuffer that N-API just made.
    Ok(Some(unsafe {
        ArrayBuffer::from_napi_value(env.raw(), value)?
    }))
}

/// Empties the buffer. The SDK calls it once per event loop turn and when
/// the buffer is full: the journal thread then writes the records. With
/// `now` (a fatal record, the end of startup, and the exit) the records are
/// in the journal when it returns.
#[napi]
pub fn journal_drain(now: bool) {
    match STAGING.get() {
        Some(staging) if now => staging.drain(true),
        Some(staging) => staging.hand_off(),
        None => {}
    }
}
