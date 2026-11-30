//! Every limit in one place. Each value comes from the "Limits" table in
//! `docs/design.md`. Tests check each limit at and beyond its boundary.

use std::time::Duration;

/// A request or response body that is stored in full.
pub const BODY_BYTES: usize = 256 * 1024;
/// Effects recorded for one operation.
pub const EFFECTS_PER_OPERATION: usize = 1_024;
/// Operations in the prefix ring buffer of one process.
pub const PREFIX_OPERATIONS: usize = 64;
/// Encoded bytes in the prefix ring buffer of one process.
pub const PREFIX_BYTES: usize = 4 * 1024 * 1024;
/// Child operations (jobs, tasks) in one capture.
pub const CHILD_OPERATIONS: usize = 16;
/// One encoded capture file.
pub const CAPTURE_BYTES: usize = 8 * 1024 * 1024;
/// Captures waiting for upload in one process.
pub const UPLOAD_CAPTURES: usize = 16;
/// Encoded bytes waiting for upload in one process.
pub const UPLOAD_BYTES: usize = 32 * 1024 * 1024;
/// Upload attempts after the first one fails.
pub const UPLOAD_RETRIES: u32 = 3;
/// The crash journal file of one process.
pub const JOURNAL_BYTES: usize = 8 * 1024 * 1024;
/// One failure capture per error identity in this interval.
pub const FAILURE_INTERVAL: Duration = Duration::from_secs(60);
/// Successes uploaded per route and status in one sampling interval.
pub const SUCCESS_BUDGET: u32 = 2;
/// The success sampling interval.
pub const SUCCESS_INTERVAL: Duration = Duration::from_secs(60);
/// Kept checks in one repository.
pub const KEPT_CHECKS: usize = 10_000;
/// Replays the minimizer may run for one capture.
pub const MINIMIZER_REPLAYS: usize = 256;
/// One frame on the replay socket.
pub const FRAME_BYTES: usize = 1024 * 1024;
/// Commits a kept check may stay `stale` before it fails the check.
pub const STALE_COMMITS: u32 = 50;
/// Characters in an identifier (capture ID, operation ID, request ID).
pub const ID_CHARS: usize = 128;
/// Characters in a short text field (route, error type, frame, message).
pub const TEXT_CHARS: usize = 1_024;
/// Bytes in the disk spool of captures that failed to upload.
pub const SPOOL_BYTES: u64 = 64 * 1024 * 1024;
/// The supervisor reports memory pressure when cgroup memory use reaches
/// this percentage of the cgroup limit.
pub const MEMORY_PRESSURE_PERCENT: u64 = 90;
/// How long the upload queue may drain at shutdown before the rest goes to
/// the spool.
pub const UPLOAD_DRAIN: Duration = Duration::from_secs(5);
