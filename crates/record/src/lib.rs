//! What a capture is.
//!
//! A capture holds one operation under test (`target`), the operations that
//! ran before it in the same process (`startup`, `prefix`), the child
//! operations it caused, and the outcome that replay must reproduce. Every
//! operation lists its effects: the inputs from outside the process, in
//! completion order. Read the modules in this order:
//!
//! 1. `limits`: every size and count limit.
//! 2. `body`: request and response bodies.
//! 3. `effect`: one hooked call and its call key.
//! 4. `outcome`: the result of an operation and its error identity.
//! 5. `operation`: one unit of work and its input.
//! 6. `capture`: the stored record.
//! 7. `encode`: canonical JSON, digests, and validation.
//! 8. `config`: `reproit.toml`.

pub mod limits;

pub mod body;
pub mod effect;
pub mod operation;
pub mod outcome;

pub mod capture;
pub mod encode;

pub mod config;

pub use body::Body;
pub use capture::{
    Capture, CaptureId, Crash, CrashKind, CrashSource, Label, PortChange, Ported, Replayability,
    Revision,
};
pub use effect::{Call, Effect, EffectKind};
pub use encode::{DecodeError, decode_capture, digest, encode_capture};
pub use operation::{Input, Operation, OperationId, OperationKind};
pub use outcome::{ErrorIdentity, Outcome, Verdict};
