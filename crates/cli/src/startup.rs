//! The hint for a call that the app made while it started. No change to the request handler can
//! answer such a call, and the usual cause is a migration that runs when the app boots.

use serde_json::Value;

/// Adds a `hint` to a divergence from before the replayed request or job. A more exact hint stays.
#[must_use]
pub fn with_hint(mut diverged: Value) -> Value {
    if diverged["startup"] == true && diverged["hint"].is_null() {
        diverged["hint"] = "the app made this call at startup, before the replayed request or \
            job began. Run migrations and warmup queries outside app boot, or skip them when \
            REPROIT_MODE=replay"
            .into();
    }
    diverged
}
