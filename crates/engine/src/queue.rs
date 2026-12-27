//! Replay: what the app sent to the local stand-ins for its job queues. The queue is not in the
//! capture, so a message is accepted without a comparison, and the report counts it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use reproit_proxy::{Attribution, Hub, Replayed};
use reproit_record::{Answer, Call, Effect, OpId, Protocol};

use crate::Replayer;

/// The hub of the stand-ins. The other proxies talk to the [`Replayer`].
pub struct QueueHub {
    replayer: Arc<Replayer>,
    messages: AtomicU64,
    read: Mutex<Option<String>>,
}

impl QueueHub {
    #[must_use]
    pub fn new(replayer: Arc<Replayer>) -> Arc<Self> {
        Arc::new(Self { replayer, messages: AtomicU64::new(0), read: Mutex::new(None) })
    }

    /// Messages accepted since the replayed request or job began.
    #[must_use]
    pub fn messages(&self) -> u64 {
        self.messages.load(Ordering::Relaxed)
    }

    /// The first command of the replayed request or job that asked a queue for data.
    #[must_use]
    pub fn first_read(&self) -> Option<String> {
        self.read.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl Hub for QueueHub {
    fn attribute(&self, _protocol: Protocol, _tag: Option<&OpId>) -> Attribution {
        Attribution::Dropped
    }

    fn record(&self, _attribution: Attribution, _effect: Effect, _support: bool) {}

    fn replay(&self, _call: &Call) -> Option<Replayed> {
        if self.replayer.started() {
            self.messages.fetch_add(1, Ordering::Relaxed);
        }
        Some(Replayed::Answer(Answer::Publish { ack: true }))
    }

    fn queue_read(&self, command: &str) {
        if self.replayer.running() {
            let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
            read.get_or_insert_with(|| command.to_owned());
        }
    }
}
