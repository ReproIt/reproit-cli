//! What a capture is.
//!
//! A capture holds one operation under test (`target`), the operations that
//! ran before it in the same process (`startup`, `prefix`), the child
//! operations it caused, and the outcome that replay must reproduce. Every
//! operation lists its effects: the inputs from outside the process, in
//! completion order. Each module starts with what it holds. The modules are
//! declared below in reading order, from limits to `reproit.toml`.

/// A string newtype that is checked when it is made or deserialized, so an
/// invalid value cannot exist. `$error` gets the rejected value as `{:?}`.
macro_rules! checked_string {
    ($(#[$meta:meta])* $name:ident, $valid:expr, $error:literal) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[derive(serde::Serialize, serde::Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = String;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                let valid: fn(&str) -> bool = $valid;
                if !valid(&value) {
                    return Err(format!($error, value));
                }
                Ok($name(value))
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> String {
                value.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

/// A fieldless enum stored as a string. `as_str` and `Display` give that string.
macro_rules! named_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$doc:meta])* $variant:ident = $text:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[derive(serde::Serialize, serde::Deserialize)]
        pub enum $name {
            $($(#[$doc])* #[serde(rename = $text)] $variant,)+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text,)+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(self.as_str())
            }
        }
    };
}

pub mod limits;

pub mod answer;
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
pub use effect::{Call, Effect, EffectKind, System};
pub use encode::{DecodeError, decode_capture, digest, encode_capture};
pub use operation::{Input, Operation, OperationId, OperationKind, Span};
pub use outcome::{ErrorIdentity, Outcome, Verdict};
