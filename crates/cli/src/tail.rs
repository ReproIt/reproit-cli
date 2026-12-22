//! The tail-capture watcher of `reproit proxy`. Another service of a trace failed, and this one
//! returned a 2xx for it. The watcher learns the trace ID from the sink and tells the recorder to
//! write the buffered ops of that trace. It fails open: a sink error costs a warning, never the app.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reproit_engine::{Recorder, Store, now_ms, printable};
use reproit_record::TraceId;
use tokio::task::JoinHandle;

use crate::config::SinkKind;
use crate::project::Project;

/// How the watcher polls: at most one poll starts per `every`, and each may wait `wait` for a
/// signal. A local folder is a cheap read. Cloud long-polls, so an idle proxy sends a request
/// every 25 seconds and still hears of a failure at once. `every` also paces retries after an
/// error, and polls of a Cloud server that answers at once instead of waiting.
#[derive(Clone, Copy)]
struct Poll {
    every: Duration,
    wait: Duration,
}

const LOCAL: Poll = Poll { every: Duration::from_millis(250), wait: Duration::ZERO };
const CLOUD: Poll = Poll { every: Duration::from_secs(1), wait: Duration::from_secs(25) };
/// How long a flushed ID is remembered. A local marker lives 60 seconds, so this is longer.
const SEEN_TTL: Duration = Duration::from_secs(120);
const MAX_SEEN: usize = 10_000;
const WARN_EVERY: Duration = Duration::from_secs(60);

/// Starts the watcher when `[trace] tail_capture_secs` is on and the sink can signal a flush.
/// An S3 bucket has no signal, so its services never flush: the buffer only expires.
pub fn spawn(project: &Project, recorder: Arc<Recorder>) -> Option<JoinHandle<()>> {
    let secs = project.config.trace.tail_capture_secs;
    let poll = match project.config.sink.kind {
        SinkKind::Local => LOCAL,
        SinkKind::Cloud => CLOUD,
        SinkKind::S3 => return None,
    };
    (secs > 0).then(|| tokio::spawn(watch(recorder, project.store.clone(), poll, secs)))
}

async fn watch(recorder: Arc<Recorder>, store: Arc<Store>, poll: Poll, window_secs: u64) {
    let mut seen: HashMap<TraceId, Instant> = HashMap::new();
    // A flush older than the buffer window cannot find anything to write.
    let mut since_ms = now_ms().saturating_sub(window_secs * 1000);
    let mut warned: Option<Instant> = None;
    loop {
        let started = Instant::now();
        match store.trace_flushes(since_ms, poll.wait).await {
            Ok((server_ms, ids)) => {
                since_ms = server_ms;
                let now = Instant::now();
                seen.retain(|_, at| now.duration_since(*at) < SEEN_TTL);
                for id in ids {
                    if seen.len() < MAX_SEEN && seen.insert(id.clone(), now).is_none() {
                        recorder.flush_trace(&id);
                    }
                }
            }
            Err(err) if warned.is_none_or(|at| started.duration_since(at) >= WARN_EVERY) => {
                warned = Some(started);
                let err = err.to_string();
                eprintln!("reproit: cannot read the trace flush signals: {}", printable(&err));
            }
            Err(_) => {}
        }
        tokio::time::sleep(poll.every.saturating_sub(started.elapsed())).await;
    }
}
