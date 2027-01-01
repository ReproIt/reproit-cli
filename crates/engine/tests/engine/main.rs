//! Engine tests, in one binary so that the shared builders compile once.

mod cloud;
mod cloud_errors;
mod common;
mod control;
mod dedup;
mod incomplete;
mod isolation;
mod job;
mod kafka;
#[path = "../../../proxy/tests/common/kafka.rs"]
mod kafka_wire;
mod known;
mod notify;
mod recorder;
mod redact;
mod replayer;
mod s3;
// The MinIO server runs in a Linux Docker container, which the Windows job does not run.
#[cfg(not(windows))]
mod s3_minio;
mod store;
mod tail;
mod tx_control;
