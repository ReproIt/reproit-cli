use chrono::{DateTime, Utc};

/// The one time source for stored timestamps, JWT expiry, and request signing.
/// SQL `NOW()` is avoided, so replay can serve every time the app reads.
pub fn now() -> DateTime<Utc> {
    reproit::time::utc()
}
