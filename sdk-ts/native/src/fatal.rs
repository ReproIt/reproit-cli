//! Fatal signals on Unix (decision 232). A segfault can come in the same
//! event loop turn as the begin record of its request, before the turn
//! drains the staging buffer. The handler wakes a drain thread, made at
//! start, and waits for it a bounded time. Then it gives the signal to the
//! handler that was there before (Node.js has one for WebAssembly traps), or
//! restores the default action and raises the signal again. So the process
//! still ends with the same signal.
//!
//! The handler only does async-signal-safe work: atomics, `write` to a pipe,
//! `nanosleep`, `sigaction`, and `raise`. The drain thread does the
//! redaction, which allocates.

use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use libc::{c_int, c_void, siginfo_t};

const SIGNALS: [c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGABRT,
];
/// How long the handler waits for the drain, in polls of `POLL_NS`: 1 s.
const WAIT_POLLS: u32 = 1_000;
const POLL_NS: libc::c_long = 1_000_000;

/// The write end of the wake pipe, or -1.
static WAKE: AtomicI32 = AtomicI32::new(-1);
/// Drains asked for by a handler, and the newest one that is done.
static ASKED: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
/// The actions that were there before, in the order of `SIGNALS`.
static PREVIOUS: OnceLock<[libc::sigaction; SIGNALS.len()]> = OnceLock::new();

/// Starts the drain thread and installs the handler, once. A failure leaves
/// the signals as they were: the per-turn drain still works.
pub fn install() {
    if PREVIOUS.get().is_some() {
        return;
    }
    let mut fds = [0 as c_int; 2];
    // SAFETY: `fds` holds two descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    for (fd, flags) in [(fds[0], 0), (fds[1], libc::O_NONBLOCK)] {
        // SAFETY: the descriptors are open. A full pipe already holds a wake,
        // so the write end must not block the handler.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fd, libc::F_SETFL, flags);
        }
    }
    // SAFETY: the thread owns the read end from here.
    let mut wakes = unsafe { File::from_raw_fd(fds[0]) };
    let spawned = std::thread::Builder::new()
        .name("reproit-fatal-drain".into())
        .spawn(move || {
            block_signals();
            let mut bytes = [0_u8; 64];
            loop {
                match wakes.read(&mut bytes) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                }
                let asked = ASKED.load(Ordering::Acquire);
                crate::guarded(|| {
                    crate::staging::drain_published();
                    Ok(())
                });
                DONE.store(asked, Ordering::Release);
            }
        });
    if spawned.is_err() {
        return;
    }
    WAKE.store(fds[1], Ordering::Release);
    // SAFETY: an all-zero sigaction is valid, and `sigaction` fills it.
    let mut previous: [libc::sigaction; SIGNALS.len()] = unsafe { std::mem::zeroed() };
    for (signal, old) in SIGNALS.iter().zip(previous.iter_mut()) {
        // SAFETY: reads the current action into `old`.
        unsafe { libc::sigaction(*signal, std::ptr::null(), old) };
    }
    if PREVIOUS.set(previous).is_err() {
        return;
    }
    // SAFETY: as above, then each field is set.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_fatal as *const () as usize;
    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    for signal in SIGNALS {
        // SAFETY: `action` is a valid handler for this signal.
        unsafe {
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(signal, &raw const action, std::ptr::null_mut());
        }
    }
}

/// The drain thread and the journal thread never take a signal that `kill`
/// sends to the process: its handler would wait for them.
pub(crate) fn block_signals() {
    // SAFETY: an empty set, then the fatal signals, for this thread only.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        for signal in SIGNALS {
            libc::sigaddset(&raw mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut());
    }
}

extern "C" fn on_fatal(signal: c_int, info: *mut siginfo_t, context: *mut c_void) {
    let fd = WAKE.load(Ordering::Acquire);
    if fd >= 0 {
        let ticket = ASKED.fetch_add(1, Ordering::AcqRel) + 1;
        let byte = 1_u8;
        // SAFETY: `write` and `nanosleep` are async-signal-safe.
        unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
        let pause = libc::timespec {
            tv_sec: 0,
            tv_nsec: POLL_NS,
        };
        for _ in 0..WAIT_POLLS {
            if DONE.load(Ordering::Acquire) >= ticket {
                break;
            }
            // SAFETY: as above.
            unsafe { libc::nanosleep(&raw const pause, std::ptr::null_mut()) };
        }
    }
    chain(signal, info, context);
}

/// Gives the signal to the previous handler, or restores the previous action
/// and raises the signal again. The signal is blocked in this handler, so it
/// arrives when the handler returns.
fn chain(signal: c_int, info: *mut siginfo_t, context: *mut c_void) {
    let Some(previous) = PREVIOUS
        .get()
        .and_then(|all| SIGNALS.iter().position(|s| *s == signal).map(|at| &all[at]))
    else {
        return;
    };
    let handler = previous.sa_sigaction;
    if handler != libc::SIG_DFL && handler != libc::SIG_IGN {
        // SAFETY: the previous action was installed with this handler and
        // these flags.
        unsafe {
            if previous.sa_flags & libc::SA_SIGINFO == 0 {
                let call: extern "C" fn(c_int) = std::mem::transmute(handler);
                call(signal);
            } else {
                let call: extern "C" fn(c_int, *mut siginfo_t, *mut c_void) =
                    std::mem::transmute(handler);
                call(signal, info, context);
            }
        }
        return;
    }
    // SAFETY: `sigaction` and `raise` are async-signal-safe.
    unsafe {
        libc::sigaction(signal, previous, std::ptr::null_mut());
        libc::raise(signal);
    }
}
