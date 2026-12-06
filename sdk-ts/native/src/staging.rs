//! The journal staging buffer of the Node.js SDK (decision 232).
//!
//! The addon owns a fixed buffer in native memory and gives it to
//! JavaScript once, as an external `ArrayBuffer`. The SDK encodes each
//! journal record into it and publishes the record with an atomic store of
//! the end offset. The engine drains the published records: it redacts and
//! seals each one and writes it to the memory-mapped journal. Plain JSON stays
//! in this anonymous memory and never reaches a file.
//!
//! Layout: word 0 (a `u32`) is the end of the published frames. Frames start
//! at `HEADER`. A frame is the `How` byte, the length of the JSON as a
//! little-endian `u32`, and the UTF-8 JSON.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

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

struct Staging {
    /// The start of `STAGING_BYTES` bytes that live until the process ends,
    /// as words, so the header is aligned.
    words: *mut u64,
    /// The offset of the first frame that is not in the journal yet. The
    /// lock also orders the drains of the JavaScript thread, the memory
    /// watch, and the fatal signal thread.
    drained: Mutex<usize>,
}

// SAFETY: `words` points to leaked memory. A thread reads only the frames
// below the published end, and JavaScript writes no byte below it until a
// reset, which holds the `drained` lock.
unsafe impl Send for Staging {}
unsafe impl Sync for Staging {}

static STAGING: OnceLock<Staging> = OnceLock::new();

impl Staging {
    fn end(&self) -> &AtomicU32 {
        // SAFETY: `words` is aligned and the header holds the end word.
        unsafe { &*self.words.cast::<AtomicU32>() }
    }

    /// Writes each published frame that is not in the journal yet, in order.
    /// `reset` (only on the JavaScript thread) then empties the buffer.
    fn drain(&self, reset: bool) {
        let mut drained = self.drained.lock().unwrap_or_else(PoisonError::into_inner);
        // Acquire: pairs with the `Atomics.store` of the SDK, so the bytes of
        // each published frame are visible here.
        let end = usize::try_from(self.end().load(Ordering::Acquire))
            .unwrap_or(0)
            .min(STAGING_BYTES);
        while *drained + FRAME <= end {
            let at = *drained;
            // SAFETY: the bytes `at..end` are published and do not change
            // until a reset, which needs the lock that this thread holds.
            let frame =
                unsafe { std::slice::from_raw_parts(self.words.cast::<u8>().add(at), end - at) };
            let length = u32::from_le_bytes([frame[1], frame[2], frame[3], frame[4]]);
            let length = usize::try_from(length).unwrap_or(usize::MAX);
            let Some(json) = frame.get(FRAME..FRAME.saturating_add(length)) else {
                // A damaged frame: the rest cannot be read.
                *drained = end;
                break;
            };
            *drained = at + FRAME + length;
            crate::write_record(json, u32::from(frame[0]));
        }
        if reset {
            *drained = HEADER as usize;
            self.end().store(HEADER, Ordering::Release);
        }
    }
}

/// Writes the published records that are not in the journal yet. Any thread
/// may call it: a memory pressure report and a fatal signal do.
pub fn drain_published() {
    if let Some(staging) = STAGING.get() {
        staging.drain(false);
    }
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

/// Writes the published records and empties the buffer. The SDK calls it
/// once per event loop turn, when the buffer is full, before a fatal record,
/// and at exit.
#[napi]
pub fn journal_drain() {
    if let Some(staging) = STAGING.get() {
        staging.drain(true);
    }
}
