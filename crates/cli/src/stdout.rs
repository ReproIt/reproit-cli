//! The one writer of command output (decision 324). A reader that closes the
//! pipe early (`reproit bugs | head`) has all it wants: later lines are
//! dropped, and the command runs to its end, cleanup included, with its own
//! exit code. Another write error is reported once and gives exit code 2.

use std::io::{ErrorKind, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

const OPEN: u8 = 0;
const READER_CLOSED: u8 = 1;
const FAILED: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(OPEN);

/// Writes `args` to stdout and flushes, unless an earlier write failed.
pub fn write(args: std::fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    if STATE.load(Relaxed) == OPEN
        && let Err(error) = out.write_fmt(args).and_then(|()| out.flush())
    {
        let closed = is_closed(&error);
        if !closed {
            eprintln!("error: cannot write to stdout: {error}");
        }
        STATE.store(if closed { READER_CLOSED } else { FAILED }, Relaxed);
    }
}

/// A closed pipe: `EPIPE` on Unix, and `ERROR_NO_DATA` on Windows, which Rust
/// also maps to `BrokenPipe`.
pub fn is_closed(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::BrokenPipe
}

/// The exit code of the command, or 2 when its output could not be written.
pub fn finish(code: ExitCode) -> ExitCode {
    if STATE.load(Relaxed) == FAILED {
        ExitCode::from(2)
    } else {
        code
    }
}

/// `println!` through [`write`].
macro_rules! outln {
    ($($arg:tt)*) => { $crate::stdout::write(format_args!("{}\n", format_args!($($arg)*))) };
}

/// `print!` through [`write`].
macro_rules! out {
    ($($arg:tt)*) => { $crate::stdout::write(format_args!($($arg)*)) };
}

pub(crate) use {out, outln};
