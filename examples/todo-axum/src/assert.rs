/// Reports a violated invariant. The app keeps serving after a failed check, and
/// Repro It captures the request as a failure.
#[track_caller]
pub fn fail(message: &str) {
    eprintln!("assertion failed: {message}");
    reproit::fail(message);
}
