//! Every limit in one place. Each value comes from the "Limits" table in
//! `docs/design.md`. Tests check each limit at and beyond its boundary.

use std::time::Duration;

/// A request or response body that is stored in full.
pub const BODY_BYTES: usize = 256 * 1024;
/// A string that redaction reads as JSON text, to apply the field rules
/// inside it (a cached row). Longer JSON text that holds a rule's key is
/// masked whole.
pub const JSON_TEXT_BYTES: usize = BODY_BYTES;
/// Nesting depth of JSON text that redaction reads. Deeper JSON text that
/// holds a rule's key is masked whole.
pub const JSON_TEXT_DEPTH: usize = 64;
/// Effects recorded for one operation.
pub const EFFECTS_PER_OPERATION: usize = 1_024;
/// Operations in the prefix ring buffer of one process.
pub const PREFIX_OPERATIONS: usize = 64;
/// Encoded bytes in the prefix ring buffer of one process.
pub const PREFIX_BYTES: usize = 4 * 1024 * 1024;
/// How long a capture waits for the operations that overlapped its target.
pub const CAPTURE_WAIT: Duration = Duration::from_secs(5);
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
/// The crash journal file of one process, with the ring of finished
/// operations, in MiB: `[capture] journal_mib`. A cgroup memory limit makes
/// it smaller (see `journal`).
pub const JOURNAL_MIB: u32 = 256;
pub const JOURNAL_MIB_MIN: u32 = 64;
pub const JOURNAL_MIB_MAX: u32 = 16_384;
/// The smallest journal file, under a small cgroup memory limit.
pub const JOURNAL_MIN_BYTES: u64 = 8 * 1024 * 1024;
/// Secrets the journal redactor of one process keeps to search for. When
/// full, the oldest secret from a request is forgotten first.
pub const JOURNAL_SECRETS: usize = 4_096;
/// How often record mode tries again to write a journal or spool directory
/// that it could not write, such as on a full disk.
pub const DISK_RETRY: Duration = Duration::from_secs(30);
/// How often a process looks for wanted requests in the sink.
pub const WANTED_INTERVAL: Duration = Duration::from_secs(30);
/// How long `reproit want` waits for an instance to upload the request.
pub const WANT_WAIT: Duration = Duration::from_secs(120);
/// The shortest `reproit want` wait: a shorter one ends before most instances
/// look at the sink even once.
pub const WANT_WAIT_MIN: Duration = Duration::from_secs(10);
/// Wanted entries a process reads in one check.
pub const WANTED_ENTRIES: usize = 64;
/// Days a capture stays in the sink unless a triage item references it.
pub const RETENTION_DAYS: u32 = 30;
/// Expired captures that the app deletes from a `dir` sink at one start.
pub const EXPIRED_CAPTURES: usize = 10_000;
/// The largest `[sink] retention_days`, and the age at which every capture
/// expires, also one that an open triage group holds.
pub const RETENTION_DAYS_MAX: u32 = 365;
/// Subjects (masked identity values) indexed for one capture. A capture
/// with more is dropped, because `remove --subject` could not find it.
pub const SUBJECTS_PER_CAPTURE: usize = 4_096;
/// Captures that one `reproit remove --subject` deletes.
pub const SUBJECT_CAPTURES: usize = 100_000;
/// The shortest `REPROIT_REDACT_KEY`, in bytes.
pub const REDACT_KEY_MIN_BYTES: usize = 32;
/// Success paths a process remembers as uploaded. When full, it forgets
/// them all, which can only allow an extra upload.
pub const SUCCESS_PATHS: usize = 4_096;
/// One failure capture per error identity in this interval. Crash captures
/// use it too, per journal directory (`crash_limit` in the engine).
pub const FAILURE_INTERVAL: Duration = Duration::from_secs(60);
/// Crash groups that the crash limit file of one journal directory holds.
pub const CRASH_GROUPS: usize = 1_024;
/// How long a route records every request in full after a failure in a
/// request that was not sampled (`[record] sample`), unless a failure there
/// is captured in full first.
pub const SAMPLE_BOOST: Duration = Duration::from_mins(10);
/// Routes that record every request in full at the same time. When full, the
/// route whose time ends first gives its place.
pub const BOOSTED_ROUTES: usize = 64;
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
/// Rows and cache keys that seeded replay writes for one capture.
pub const SEEDED_ROWS: usize = 10_000;
/// Seeded replays of a capture whose operations overlapped.
pub const SEEDED_RUNS: usize = 20;
/// Seeded replay time for one capture, all runs together.
pub const SEEDED_TIME: Duration = Duration::from_secs(120);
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
/// Differences that `reproit diff` lists. It counts the rest.
pub const DIFF_LINES: usize = 20;
/// JSON leaves that `reproit diff` reads from one capture.
pub const DIFF_LEAVES: usize = 4_096;
/// Failures, and successes, that `reproit diff` reads, newest first.
pub const DIFF_CAPTURES: usize = 256;
