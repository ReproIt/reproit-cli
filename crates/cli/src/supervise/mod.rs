//! Starts the child of `reproit run` and reports how it ended. Each host has
//! its own way to pass stop requests to the child.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{prepare, spawn};
#[cfg(windows)]
pub use windows::{prepare, spawn};

/// How the child ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The exit code. On Windows it is the full 32-bit value.
    Code(i32),
    /// The Unix signal number that killed the child.
    #[cfg(unix)]
    Signal(i32),
}
