//! The hash seed of a Python app. Python hashes strings with a random seed in each process, so a
//! query that lists a `set` (Django `get_for_models`) has another order in each replay. Record
//! mode draws the seed that Python would draw, one for each run, and replay gives it back.

pub const NAME: &str = "PYTHONHASHSEED";

/// The seed for a recorded app: the one in the shell, else a random one. `None` for a value that
/// Python refuses, which then reaches the app as it is. Never 0 by itself, because 0 turns the
/// randomization off, and that protects a server from hash flooding.
#[must_use]
pub fn for_record(shell: Option<&str>) -> Option<u32> {
    match shell {
        None | Some("" | "random") => {
            let mut random = [0; 4];
            reproit_engine::os_random(&mut random);
            Some(u32::from_le_bytes(random).max(1))
        }
        Some(seed) => seed.parse().ok(),
    }
}

/// The variable that gives the app `seed`.
#[must_use]
pub fn env(seed: u32) -> (String, String) {
    (NAME.to_owned(), seed.to_string())
}
