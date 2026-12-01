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
