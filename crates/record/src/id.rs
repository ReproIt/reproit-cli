//! Validated string IDs. Each is checked when it is made or read, so code that holds one never
//! checks it again.

use crate::{Protocol, RecordError};

macro_rules! validated_id {
    ($(#[$doc:meta])* $name:ident, $what:literal, $check:expr) => {
        $(#[$doc])*
        #[derive(
            Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = RecordError;

            fn try_from(value: String) -> Result<Self, RecordError> {
                let check: fn(&str) -> bool = $check;
                if check(&value) { Ok(Self(value)) } else { Err(RecordError::invalid($what, value)) }
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

validated_id!(
    /// An operation ID: 1 to 64 characters of `[A-Za-z0-9_-]`. Shims make it, and it travels in
    /// the `x-reproit-op` header and in `/*reproit:<op>*/` SQL comments.
    OpId,
    "op id",
    is_token
);

validated_id!(
    /// A trace ID: the same shape as an op ID. It travels in the `x-reproit-trace` header, and
    /// every service that a request reaches writes it into its capture.
    TraceId,
    "trace id",
    is_token
);

validated_id!(
    /// A capture ID: `f-<13-digit unix ms>-<8 hex>`, for example `f-1797166492921-18bb0d50`.
    CaptureId,
    "capture id",
    |v| matches!(v.split('-').collect::<Vec<_>>()[..], ["f", ms, rand]
        if ms.len() == 13 && ms.bytes().all(|b| b.is_ascii_digit()) && rand.len() == 8 && is_hex(rand))
);

validated_id!(
    /// `<protocol>:<verb>:<12 hex digits>`, for example `pg:select:3fa2c4e1b0d9`.
    CallKey,
    "call key",
    |v| matches!(v.split(':').collect::<Vec<_>>()[..], [proto, verb, hash]
        if Protocol::from_key_prefix(proto).is_some()
            && (1..=24).contains(&verb.len())
            && verb.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && hash.len() == 12 && is_hex(hash))
);

/// 1 to 64 characters of `[A-Za-z0-9_-]`: the shape of an op ID and a trace ID.
fn is_token(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_hex(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl CaptureId {
    /// The ID for a capture recorded at `unix_ms` with 32 random bits.
    #[must_use]
    pub fn new(unix_ms: u64, random: u32) -> Self {
        Self(format!("f-{unix_ms:013}-{random:08x}"))
    }
}

impl CallKey {
    /// Only `Call::key` makes keys without the check, because it builds them in the valid shape.
    pub(crate) fn new_unchecked(value: String) -> Self {
        Self(value)
    }

    /// # Panics
    /// Never: a key is validated when it is made.
    #[must_use]
    pub fn protocol(&self) -> Protocol {
        let prefix = self.0.split(':').next().unwrap_or_default();
        Protocol::from_key_prefix(prefix).expect("a validated key has a known prefix")
    }
}
