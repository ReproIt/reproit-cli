//! Loud, rate-limited warnings for failed capture writes. The app keeps running, but the
//! person at the terminal must see that captures are lost while it happens.

use std::time::{Duration, Instant};

use crate::{EngineError, Redactor};

/// The least time between two warning lines for one sink.
pub const WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Decides which failures print. The caller passes the clock, so tests need no sleep.
#[derive(Debug, Default)]
pub(crate) struct Throttle {
    last: Option<Instant>,
    suppressed: u64,
}

impl Throttle {
    /// `Some(n)` when a warning prints now, with `n` warnings held back since the last print.
    /// `None` when this one is held back.
    pub(crate) fn check(&mut self, now: Instant) -> Option<u64> {
        let due = self.last.is_none_or(|last| now.saturating_duration_since(last) >= WARN_INTERVAL);
        if !due {
            self.suppressed += 1;
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.suppressed))
    }
}

/// The warning line, with secrets of the error text masked. Errors from a sink can hold a
/// presigned URL, a bearer token, or an API key.
pub(crate) fn line(
    redactor: &Redactor,
    id: &str,
    sink: &str,
    err: &EngineError,
    suppressed: u64,
) -> String {
    let mut reason = err.to_string().replace('\n', " ");
    redactor.text(&mut reason);
    let more = match suppressed {
        0 => String::new(),
        n => format!(" ({n} more failures since the last warning)"),
    };
    format!("reproit: could not save capture {id} to {sink}: {reason}{more}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_first_holds_back_then_resumes_with_count() {
        let (mut throttle, t0) = (Throttle::default(), Instant::now());
        assert_eq!(throttle.check(t0), Some(0));
        assert_eq!(throttle.check(t0 + Duration::from_secs(1)), None);
        assert_eq!(throttle.check(t0 + WARN_INTERVAL.mul_f32(0.99)), None);
        assert_eq!(throttle.check(t0 + WARN_INTERVAL), Some(2));
        assert_eq!(throttle.check(t0 + WARN_INTERVAL + Duration::from_secs(1)), None);
        assert_eq!(throttle.check(t0 + WARN_INTERVAL * 2), Some(1));
        assert_eq!(throttle.check(t0 + WARN_INTERVAL * 3), Some(0));
    }

    #[test]
    fn masks_presigned_url_and_api_key() {
        let url = "https://bucket.s3.example.com/a.cap?X-Amz-Credential=AKIDEXAMPLE%2F2026&\
                   X-Amz-Signature=deadbeef01&Expires=99";
        let err = EngineError::Transport(format!(
            "PUT {url} failed, key reproit_live_abcdef123456, Authorization: Bearer tok.en-1, \
             https://user:hunter2@host/x, sk-abcdefgh12345"
        ));
        let text = line(&Redactor::new(&[], &[]), "c1", "S3 bucket", &err, 3);
        for secret in ["deadbeef01", "AKIDEXAMPLE", "Expires=99", "abcdef123456", "tok.en-1"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert!(!text.contains("hunter2") && !text.contains("abcdefgh12345"), "{text}");
        assert!(text.starts_with("reproit: could not save capture c1 to S3 bucket: "), "{text}");
        assert!(text.ends_with("(3 more failures since the last warning)"), "{text}");
    }

    #[test]
    fn masks_each_free_text_secret_class_on_stderr() {
        let err = EngineError::Transport(
            "Cookie: session=CANARYAAAA1 password=CANARYBBBB2 REPROIT_KEY=CANARYCCCC3 \
             sk_test_CANARYDDDD4 rk_live_CANARYEEEE5 sk-CANARYFFFF6"
                .to_owned(),
        );
        let text = line(&Redactor::new(&[], &[]), "c1", "S3 bucket", &err, 0);
        assert!(!text.contains("CANARY"), "{text}");
    }
}
