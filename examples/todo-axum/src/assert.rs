/// Reports a violated invariant. The app keeps serving after a failed check so
/// the bug is observable in traffic, and the SDK conversion routes this hook to
/// the Repro It assertion API.
pub fn fail(message: &str) {
    eprintln!("assertion failed: {message}");
}
