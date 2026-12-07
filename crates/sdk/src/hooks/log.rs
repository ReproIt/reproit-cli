//! Error logs: an error-level `tracing` event inside an operation is a
//! failure, like `reproit::fail`. It catches an error that the app catches,
//! logs, and turns into a 200 or a 4xx. The response does not change.
//!
//! Rust cannot patch the global subscriber, so the app adds this layer to
//! its own: `tracing_subscriber::registry().with(reproit::log::Layer)`.
//! `reproit init` adds it, and `serve` warns when it is missing.
//! `[capture] error_logs = false` turns it off. Only events from the app's
//! own source count: cargo gives a relative file path to workspace crates
//! and an absolute one to dependencies, so a library that logs an error it
//! handles itself does not fail the operation.
//!
//! `Mask` masks the lines that the fmt layer writes (decision 257).

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;
use std::sync::OnceLock;

use reproit_engine::buffer::{Recorder, rules_redactor};
use reproit_engine::serve::ENV_MODE;
use tracing_core::field::{Field, Visit};
use tracing_core::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;

use crate::mode;

/// Characters of the logged message kept in the error identity.
const MESSAGE_CHARS: usize = 1_000;

/// Add it to the app's `tracing` subscriber.
#[derive(Clone, Copy, Debug, Default)]
pub struct Layer;

impl<S: Subscriber> tracing_subscriber::Layer<S> for Layer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let metadata = event.metadata();
        let file = metadata.file().unwrap_or_default();
        if *metadata.level() != Level::ERROR || !Path::new(file).is_relative() {
            return;
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        let text: String = message.0.chars().take(MESSAGE_CHARS).collect();
        mode::error_log(file, metadata.line().unwrap_or(0), &text);
    }
}

/// Warns when the app's subscriber has no `Layer`, because its error logs
/// then make no failure capture (decision 235). `serve` calls it once, as
/// serving starts: the app often sets its subscriber after `init!`, and
/// always before it serves. Replay, `off`, and `error_logs = false` stay
/// quiet.
pub(crate) fn warn_if_missing() {
    let quiet = mode::mode() != mode::Mode::Record
        || !reproit_engine::buffer::capture_rules().error_logs
        || tracing_core::dispatcher::get_default(|d| d.downcast_ref::<Layer>().is_some());
    if !quiet {
        eprintln!(
            "reproit: error logs make no failure captures: \
             add .with(reproit::log::Layer) to the tracing subscriber"
        );
    }
}

/// The message, then each other field as ` name=value`.
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if self.0.len() > MESSAGE_CHARS {
            return;
        }
        if field.name() == "message" {
            self.0.insert_str(0, &format!("{value:?}"));
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
}

/// A writer for the `tracing` fmt output that masks personal data and
/// secrets in each line before the inner writer gets it (decision 257):
/// `fmt().with_writer(|| reproit::log::Mask(std::io::stdout()))`. The masks
/// are the capture masks of the same values. A line is never dropped. The
/// fmt layer writes one event in one call, so each call is one line.
/// `[redact] app_logs = "raw"` and `REPROIT_MODE=off` write lines as they are.
#[derive(Clone, Copy, Debug, Default)]
pub struct Mask<W>(pub W);

impl<W: Write> Write for Mask<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match masked(buf) {
            Some(line) => self.0.write_all(line.as_bytes())?,
            None => self.0.write_all(buf)?,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// The masked line, or `None` to write `buf` as it is. A fault in masking
/// writes the line as it is, as an SDK fault never changes the app.
fn masked(buf: &[u8]) -> Option<String> {
    static OFF: OnceLock<bool> = OnceLock::new();
    let off = OFF.get_or_init(|| std::env::var(ENV_MODE).is_ok_and(|mode| mode == "off"));
    let line = std::str::from_utf8(buf).ok().filter(|_| !off)?;
    let redactor = mode::recorder().map_or_else(rules_redactor, Recorder::redactor);
    redactor.masks_app_logs().then_some(())?;
    mode::guarded(|| redactor.mask_log(line)).flatten()
}

#[cfg(test)]
mod tests;
