//! The Repro It record: what a capture holds, how a call gets its key, what an `--answer` file
//! holds, and the control messages that shims send. Every other crate reads and writes captures
//! only through these types, and every read goes through strict validation.

mod answer;
mod body;
mod capture;
mod control;
mod effect;
mod error;
mod id;
mod job;
mod mssql;
mod mssql_answer;
mod mssql_value;
mod pg_answer;
mod ticks;
mod timezone;

pub use answer::{Answer, Fault, RedisValue, answer_template, call_template};
pub use body::Body;
pub use capture::{
    Capture, CaptureId, CaptureStatus, ErrorIdentity, FORMAT, HttpRequest, HttpResponse, Kind,
    Limits, MAX_KEPT_SECRET_BYTES, MAX_NAME_CHARS, OpId, Origin, Outcome, TraceId, clean_name,
    label,
};
pub use control::{EngineFrame, EngineMsg, Mode, ShimFrame, ShimMsg, SkipReason, TraceLink};
pub use effect::{Call, CallKey, Effect, KafkaRecord, PgStep, Protocol, Reply, collapse_sql};
pub use error::RecordError;
pub use job::{JOB_METHOD, JobTrigger};
pub use mssql::{MssqlKind, MssqlParam};
pub use mssql_answer::{MssqlCell, MssqlType};
pub use mssql_value::parse_uuid;
pub use pg_answer::{PgType, timestamp_micros, timestamp_text, timestamptz_micros};
pub use ticks::{MAX_VALUE_NAME_BYTES, RESERVED_VALUE_PREFIX, Ticks, is_value_name};
pub use timezone::{is_timezone, offset_only_change};
