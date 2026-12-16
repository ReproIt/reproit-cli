//! Tail capture: a bounded in-memory buffer of completed 2xx ops that belong to a trace. A
//! downstream failure of the trace can flush them, so that the service that returned bad data
//! with a 200 still gets a capture. A normal op pays only a lock and a push here: no redaction,
//! no encryption, no disk, and no network. Everything leaves through `seal` and `spawn_save`.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use reproit_record::{
    CaptureStatus, Effect, HttpRequest, OpId, Outcome, Ticks, TraceId, TraceLink,
};

use super::Recorder;

/// What the buffer counts for an entry or an effect beyond their bodies, for the structs, the
/// strings, and the allocator. A guess that errs high keeps the byte cap strict.
const ENTRY_OVERHEAD: usize = 1_024;
const EFFECT_OVERHEAD: usize = 256;

/// The in-memory parts of an ended op. Nothing in it is redacted yet.
pub(super) struct Held {
    pub op: OpId,
    pub request: HttpRequest,
    pub outcome: Outcome,
    pub effects: Vec<Effect>,
    pub ticks: Ticks,
    pub link: TraceLink,
}

impl Held {
    fn size(&self) -> usize {
        let pairs = |h: &[(String, String)]| -> usize {
            h.iter().map(|(k, v)| k.len() + v.len() + 32).sum()
        };
        let response = self.outcome.response.as_ref();
        let response = response.map_or(0, |r| r.body.len() + pairs(&r.headers));
        let effects: usize = self.effects.iter().map(|e| e.body_bytes() + EFFECT_OVERHEAD).sum();
        ENTRY_OVERHEAD
            + self.request.body.len()
            + self.request.target.len()
            + pairs(&self.request.headers)
            + response
            + effects
    }
}

struct Entry {
    at: Instant,
    bytes: usize,
    held: Held,
}

#[derive(Default)]
struct Queue {
    entries: VecDeque<Entry>,
    bytes: usize,
}

impl Queue {
    fn pop(&mut self) {
        if let Some(entry) = self.entries.pop_front() {
            self.bytes -= entry.bytes;
        }
    }
}

pub(super) struct Tail {
    window: Duration,
    cap: usize,
    queue: Mutex<Queue>,
}

impl Tail {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops the entries older than the window. They sit in arrival order.
    fn expire(&self, queue: &mut Queue, now: Instant) {
        let old = |e: &Entry| now.saturating_duration_since(e.at) >= self.window;
        while queue.entries.front().is_some_and(old) {
            queue.pop();
        }
    }

    /// Keeps `held`, oldest entries out first. An entry larger than the cap is never kept.
    fn push(&self, held: Held) {
        let bytes = held.size();
        if bytes > self.cap {
            return;
        }
        let (now, mut queue) = (Instant::now(), self.queue());
        self.expire(&mut queue, now);
        while queue.bytes + bytes > self.cap {
            queue.pop();
        }
        queue.bytes += bytes;
        queue.entries.push_back(Entry { at: now, bytes, held });
    }

    /// Removes and returns the live entries of `trace`, oldest first.
    fn take(&self, trace: &TraceId) -> Vec<Held> {
        let mut queue = self.queue();
        self.expire(&mut queue, Instant::now());
        let all = std::mem::take(&mut queue.entries);
        let (hit, keep): (VecDeque<_>, VecDeque<_>) =
            all.into_iter().partition(|e| e.held.link.trace.as_ref() == Some(trace));
        queue.bytes = keep.iter().map(|e| e.bytes).sum();
        queue.entries = keep;
        hit.into_iter().map(|e| e.held).collect()
    }
}

impl Recorder {
    /// Keeps the 2xx ops that carry a trace ID for `window`, in at most `max_bytes` of memory,
    /// so that `flush_trace` can write them (`[trace] tail_capture_secs`, `tail_buffer_mb`).
    /// A zero window turns it off. Only the first call counts.
    pub fn set_tail_capture(&self, window: Duration, max_bytes: usize) {
        if !window.is_zero() {
            let _ = self.tail.set(Tail { window, cap: max_bytes, queue: Mutex::default() });
        }
    }

    /// True when a traced request is worth its response, because tail capture may flush it.
    pub(super) fn tail_wants(&self, link: &TraceLink) -> bool {
        self.tail.get().is_some() && link.trace.is_some()
    }

    /// Buffers a completed op when it is a traced 2xx and tail capture is on.
    pub(super) fn hold(&self, held: Held) {
        let kept = held.link.trace.is_some() && (200..300).contains(&held.outcome.status);
        if let Some(tail) = self.tail.get().filter(|_| kept) {
            tail.push(held);
        }
    }

    /// Writes the buffered ops of `trace` as `success` captures with their response, effects,
    /// boot, and support. Another service of the trace failed, so these ops are evidence.
    pub fn flush_trace(&self, trace: &TraceId) {
        let Some(tail) = self.tail.get() else { return };
        for held in tail.take(trace) {
            if let Some(capture) = self.seal(held, CaptureStatus::Failed) {
                self.spawn_save(capture);
            }
        }
    }
}
