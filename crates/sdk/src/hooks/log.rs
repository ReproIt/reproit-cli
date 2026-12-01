//! Error logs: an error-level `tracing` event inside an operation is a
//! failure, like `reproit::fail`. It catches an error that the app catches,
//! logs, and turns into a 200 or a 4xx. The response does not change.
//!
//! Rust cannot patch the global subscriber, so the app adds this layer to
//! its own: `tracing_subscriber::registry().with(reproit::log::Layer)`.
//! `[capture] error_logs = false` turns it off. Only events from the app's
//! own source count: cargo gives a relative file path to workspace crates
//! and an absolute one to dependencies, so a library that logs an error it
//! handles itself does not fail the operation.

use std::fmt::Write as _;
use std::path::Path;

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
