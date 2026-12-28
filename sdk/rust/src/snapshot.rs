//! Copies of host values for a capture. A `Serialize`, `Deserialize`, or `Display` of the app
//! must never fail a live request, and a deep value must never cost the whole capture.

#[cfg(not(target_arch = "wasm32"))]
use std::any::Any;
use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The most nested arrays and objects of one recorded value. The engine reads at most 127
/// levels, and the frame and the capture add 4. The Node.js and Python SDKs use the same limit.
pub(crate) const MAX_VALUE_DEPTH: usize = 100;

/// The only key of the object that stands for a value that was not recorded. It has no dot and
/// no colon, so `reproit export` keeps it.
const UNRECORDED: &str = "reproit_unrecorded";

/// The least time between two warnings, so that a bad value in a busy route cannot flood.
const WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Why a value has no copy.
#[derive(Debug)]
pub(crate) enum Unrecorded {
    // The edge recorder takes a JSON tree, so it runs no code of the app.
    #[cfg(not(target_arch = "wasm32"))]
    Panicked,
    #[cfg(not(target_arch = "wasm32"))]
    NotJson,
    TooDeep(usize),
}

impl fmt::Display for Unrecorded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Panicked => f.write_str("its Serialize panicked"),
            #[cfg(not(target_arch = "wasm32"))]
            Self::NotJson => f.write_str("it has no exact JSON form"),
            Self::TooDeep(max) => write!(f, "it is nested deeper than {max} levels"),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Runs code of the app. `None` when it panics. The panic hook of the app still runs, and with
/// `panic = "abort"` the process ends. The panic does not become the identity of a later error.
pub(crate) fn guarded<T>(f: impl FnOnce() -> T) -> Option<T> {
    let identity = crate::layer::take_panic();
    let out = catch_unwind(AssertUnwindSafe(f)).map_err(discard).ok();
    crate::layer::put_panic(identity);
    out
}

#[cfg(not(target_arch = "wasm32"))]
/// The `Drop` of a panic payload is code of the app too, and can panic again.
fn discard(payload: Box<dyn Any + Send>) {
    if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        std::mem::forget(second);
    }
}

/// The marker that a capture holds in the place of a value, so that a replay can tell it from a
/// recorded `null`.
pub(crate) fn marker(why: &Unrecorded) -> Value {
    json!({UNRECORDED: why.to_string()})
}

#[cfg(not(target_arch = "wasm32"))]
/// Why the value in this place was not recorded, when `value` is a [`marker`].
pub(crate) fn unrecorded(value: &Value) -> Option<&str> {
    let object = value.as_object().filter(|o| o.len() == 1)?;
    object.get(UNRECORDED)?.as_str()
}

/// Warns that a value is missing from captures, at most once in [`WARN_INTERVAL`].
pub(crate) fn warn(what: &str, why: &Unrecorded) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    // `Instant` panics on Workers, and `eprintln` prints nothing there.
    if cfg!(target_arch = "wasm32") {
        return;
    }
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if last.is_none_or(|at| at.elapsed() >= WARN_INTERVAL) {
        *last = Some(Instant::now());
        eprintln!("reproit: {what} is not recorded, because {why}. The app keeps its value.");
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod serialize {
    use std::io;

    use serde::Serialize;
    use serde_json::Value;

    use super::{MAX_VALUE_DEPTH, Unrecorded, guarded};

    /// Collects JSON text and stops the serializer at `max_depth`. This bounds the stack, also
    /// for a value that is 100,000 levels deep or that holds itself.
    struct Bounded {
        out: Vec<u8>,
        max_depth: usize,
        /// Refuse an integer that a reader of a JSON tree would round.
        exact: bool,
        depth: usize,
        in_string: bool,
        escaped: bool,
        refused: Option<Unrecorded>,
    }

    impl Bounded {
        fn scan(&mut self, byte: u8) {
            if self.in_string {
                self.in_string = self.escaped || byte != b'"';
                self.escaped = !self.escaped && byte == b'\\';
            } else if byte == b'"' {
                self.in_string = true;
            } else if matches!(byte, b'[' | b'{') {
                self.depth += 1;
                if self.depth > self.max_depth {
                    self.refused = Some(Unrecorded::TooDeep(self.max_depth));
                }
            } else if matches!(byte, b']' | b'}') {
                self.depth = self.depth.saturating_sub(1);
            }
        }
    }

    impl io::Write for Bounded {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            // The serializer writes a whole number in one call.
            if self.exact && !self.in_string && is_wide_integer(buf) {
                self.refused = Some(Unrecorded::NotJson);
            }
            for byte in buf {
                self.scan(*byte);
            }
            if self.refused.is_some() {
                return Err(io::Error::other("refused"));
            }
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// An integer outside `i64` and `u64`.
    fn is_wide_integer(buf: &[u8]) -> bool {
        let digits = buf.strip_prefix(b"-").unwrap_or(buf);
        if digits.len() < 19 || !digits.iter().all(u8::is_ascii_digit) {
            return false;
        }
        std::str::from_utf8(buf)
            .is_ok_and(|text| text.parse::<i64>().is_err() && text.parse::<u64>().is_err())
    }

    fn write<T: Serialize + ?Sized>(
        value: &T,
        max_depth: usize,
        exact: bool,
    ) -> Result<Vec<u8>, Unrecorded> {
        let mut to = Bounded {
            out: Vec::new(),
            max_depth,
            exact,
            depth: 0,
            in_string: false,
            escaped: false,
            refused: None,
        };
        let done = guarded(|| serde_json::to_writer(&mut to, value).is_ok());
        match (to.refused, done) {
            (Some(why), _) => Err(why),
            (None, None) => Err(Unrecorded::Panicked),
            (None, Some(false)) => Err(Unrecorded::NotJson),
            (None, Some(true)) => Ok(to.out),
        }
    }

    /// The JSON text of a value, at most `max_depth` levels deep.
    pub(crate) fn text<T: Serialize + ?Sized>(
        value: &T,
        max_depth: usize,
    ) -> Result<String, Unrecorded> {
        let bytes = write(value, max_depth, false)?;
        String::from_utf8(bytes).map_err(|_| Unrecorded::NotJson)
    }

    /// A JSON copy of a value that a capture can hold. It runs `Serialize` one time.
    pub(crate) fn snapshot<T: Serialize + ?Sized>(value: &T) -> Result<Value, Unrecorded> {
        let bytes = write(value, MAX_VALUE_DEPTH, true)?;
        serde_json::from_slice(&bytes).map_err(|_| Unrecorded::NotJson)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use serialize::{snapshot, text};

/// The same limit for a JSON tree that the app built itself.
#[cfg(feature = "edge")]
pub(crate) fn bounded(value: Value) -> Result<Value, Unrecorded> {
    let mut stack = vec![(&value, 1)];
    let mut deep = false;
    while let Some((at, depth)) = stack.pop() {
        let children: Box<dyn Iterator<Item = &Value>> = match at {
            Value::Array(items) => Box::new(items.iter()),
            Value::Object(fields) => Box::new(fields.values()),
            _ => continue,
        };
        if depth > MAX_VALUE_DEPTH {
            deep = true;
            break;
        }
        stack.extend(children.map(|child| (child, depth + 1)));
    }
    if !deep {
        return Ok(value);
    }
    dismantle(value);
    Err(Unrecorded::TooDeep(MAX_VALUE_DEPTH))
}

/// Drops a deep tree with no recursion, which could overflow the stack.
#[cfg(feature = "edge")]
fn dismantle(value: Value) {
    let mut stack = vec![value];
    while let Some(at) = stack.pop() {
        match at {
            Value::Array(items) => stack.extend(items),
            Value::Object(fields) => stack.extend(fields.into_iter().map(|(_, v)| v)),
            _ => {}
        }
    }
}
