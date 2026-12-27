//! The values an operation read from the clock, the random source, the environment, and the
//! app's own state, which replay gives back in the same order.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Limits, RecordError};

/// Values the app read from the clock, the random source, and the environment, in read order.
/// `clock` is Unix time in milliseconds. `rand` values are in `[0, 1)`. `auth` holds the claims
/// that each auth verification returned at record time (`null` when it failed), never a token.
/// `values` holds the in-memory state that each `record_value(name, f)` call read, by name.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ticks {
    pub clock: Vec<f64>,
    pub rand: Vec<f64>,
    pub uuid: Vec<String>,
    pub env: BTreeMap<String, Option<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auth: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, Vec<serde_json::Value>>,
}

/// The longest name of a recorded value, in bytes.
pub const MAX_VALUE_NAME_BYTES: usize = 256;

/// Value names that the shims use for their own reads, such as random bytes. They are not values of
/// the app, and they can hold the bytes of a token.
pub const RESERVED_VALUE_PREFIX: &str = "reproit:";

/// A name that a recorded value may have: 1 to 256 bytes, no control characters.
#[must_use]
pub fn is_value_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_VALUE_NAME_BYTES && !name.chars().any(char::is_control)
}

impl Ticks {
    #[must_use]
    pub fn len(&self) -> usize {
        let values: usize = self.values.values().map(Vec::len).sum();
        let lists = [self.clock.len(), self.rand.len(), self.uuid.len(), self.env.len()];
        lists.iter().sum::<usize>() + self.auth.len() + values
    }

    /// The values that the app read through `record_value`.
    pub fn app_values(&self) -> impl Iterator<Item = (&String, &Vec<serde_json::Value>)> {
        self.values.iter().filter(|(name, _)| !name.starts_with(RESERVED_VALUE_PREFIX))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// # Errors
    /// A value is out of range or over a limit.
    pub fn validate(&self, limits: Limits) -> Result<(), RecordError> {
        RecordError::check_size("ticks", self.len(), limits.max_ticks)?;
        if let Some(bad) = self.clock.iter().find(|v| !v.is_finite() || **v < 0.0) {
            return Err(RecordError::invalid("ticks.clock", bad.to_string()));
        }
        if let Some(bad) = self.rand.iter().find(|v| !(0.0..1.0).contains(*v)) {
            return Err(RecordError::invalid("ticks.rand", bad.to_string()));
        }
        if let Some(bad) = self.uuid.iter().find(|u| !is_uuid(u)) {
            return Err(RecordError::invalid("ticks.uuid", bad.clone()));
        }
        self.validate_values(limits)
    }

    /// An empty list is refused, so that `max_ticks` also bounds the number of names.
    fn validate_values(&self, limits: Limits) -> Result<(), RecordError> {
        for (name, list) in &self.values {
            if !is_value_name(name) || list.is_empty() {
                return Err(RecordError::invalid("ticks.values", name.clone()));
            }
            for value in list {
                let bytes = serde_json::to_vec(value)?.len();
                RecordError::check_size("ticks.values value", bytes, limits.max_body_bytes)?;
            }
        }
        Ok(())
    }
}

fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}
