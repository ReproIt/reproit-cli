//! Test-only routes that end the process, for the crash acceptance test
//! (`examples/crash.sh`). They exist only when `EXAMPLE_CRASH_ROUTES` is set.
//! Each has a `// CRASH` line that the test edits to fix it.

use axum::Router;
use axum::routing::get;

use crate::state::AppState;

/// Memory the `/crash/memory` route holds: more than the container limit.
const ALLOCATION_BYTES: usize = 512 * 1024 * 1024;
const CHUNK_BYTES: usize = 8 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/crash/panic", get(panic))
        .route("/crash/segfault", get(segfault))
        .route("/crash/memory", get(memory))
        .route("/crash/slow", get(slow))
}

async fn panic() -> &'static str {
    abort_on_panic(); // CRASH panic
    "ok"
}

/// A panic cannot unwind out of an `extern "C"` function, so it aborts the
/// process: a fatal panic, as with `panic = "abort"`.
extern "C" fn abort_on_panic() {
    panic!("fatal panic in /crash/panic");
}

#[allow(unsafe_code)]
async fn segfault() -> &'static str {
    // SAFETY: none. This write to address zero ends the process with SIGSEGV.
    unsafe { std::ptr::null_mut::<u8>().write_volatile(1) }; // CRASH segfault
    "ok"
}

async fn memory() -> String {
    let total = ALLOCATION_BYTES; // CRASH memory
    let mut held: Vec<Vec<u8>> = Vec::new();
    while held.len() * CHUNK_BYTES < total {
        // Filled with ones, so every page is really used.
        held.push(vec![1_u8; CHUNK_BYTES]);
        // Slow growth, so the supervisor can see the memory pressure. The
        // pause is not an input, so it needs no hook.
        #[allow(clippy::disallowed_methods)]
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    format!(
        "held {} bytes",
        std::hint::black_box(&held).len() * CHUNK_BYTES
    )
}

/// A request that is still running when the test kills the container.
async fn slow() -> &'static str {
    reproit::time::sleep(std::time::Duration::from_secs(30)).await;
    "ok"
}
