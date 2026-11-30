use chrono::{DateTime, Utc};

/// The one time source for stored timestamps, JWT expiry, and request signing.
/// Routing every read through here lets the SDK conversion replace the clock
/// in one place, and SQL `NOW()` is avoided for the same reason.
pub fn now() -> DateTime<Utc> {
    Utc::now()
}
