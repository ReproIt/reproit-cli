//! Unix: the supervisor blocks the forwarded signals in every thread, and
//! one thread takes them with `sigwait` and sends them to the child. Another
//! thread waits for the child. When the supervisor is PID 1 on Linux, that
//! thread also reaps orphaned processes, like `tini`.

// Signals and `waitid` have no safe wrapper in the standard library. Each
// `unsafe` block states the invariant it relies on.
#![allow(unsafe_code)]

use std::io;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Command, ExitStatus};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};

use libc::{SIGALRM, SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH};

use crate::crash::Ending;

/// Stop and control requests that the child must see. Fault signals
/// (`SIGSEGV`) belong to the process that caused them, and `SIGKILL` and
/// `SIGSTOP` cannot be caught.
const FORWARDED: [libc::c_int; 9] = [
    SIGTERM, SIGINT, SIGHUP, SIGQUIT, SIGUSR1, SIGUSR2, SIGWINCH, SIGALRM, SIGCONT,
];

fn forwarded_set() -> libc::sigset_t {
    // SAFETY: `sigemptyset` initializes the set before `sigaddset` uses it,
    // and every number in FORWARDED is a valid signal.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        for signal in FORWARDED {
            libc::sigaddset(&raw mut set, signal);
        }
        set
    }
}

/// Blocks the forwarded signals. Call it before any thread starts, so every
/// thread inherits the mask and only the forwarding thread takes them.
pub fn prepare() {
    let set = forwarded_set();
    // SAFETY: `set` is initialized and the old mask is not requested.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut()) };
}

/// Starts the child. The receiver gets its ending once.
pub fn spawn(command: &mut Command) -> io::Result<Receiver<Ending>> {
    let set = forwarded_set();
    #[cfg(target_os = "linux")]
    let parent = libc::pid_t::try_from(std::process::id()).map_err(io::Error::other)?;
    // The child must not inherit the blocked mask. The standard library
    // clears it on Linux but not on macOS. On Linux a supervisor killed by
    // `SIGKILL` also kills the child, which would else run on with no
    // supervisor, and the check catches a supervisor that died before it.
    // The signal follows the forking thread, so `run` spawns on the main thread.
    // SAFETY: the hook runs between fork and exec and calls only
    // `pthread_sigmask`, `prctl`, and `getppid`, which are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 || libc::getppid() != parent
            {
                return Err(io::Error::other("the supervisor ended"));
            }
            Ok(())
        });
    }
    let pid = libc::pid_t::try_from(command.spawn()?.id()).map_err(io::Error::other)?;
    // True until the child is reaped. A reaped PID can belong to a new
    // process, so no signal goes to it after that.
    let alive = Arc::new(Mutex::new(true));
    let forward_alive = Arc::clone(&alive);
    std::thread::spawn(move || forward(pid, &forward_alive));
    let (sender, receiver) = mpsc::channel();
    let reap_orphans = cfg!(target_os = "linux") && std::process::id() == 1;
    std::thread::spawn(move || sender.send(wait(pid, &alive, reap_orphans)));
    Ok(receiver)
}

fn forward(pid: libc::pid_t, alive: &Mutex<bool>) {
    let set = forwarded_set();
    loop {
        let mut signal = 0;
        // SAFETY: `set` is initialized and `signal` is a valid out pointer.
        if unsafe { libc::sigwait(&raw const set, &raw mut signal) } != 0 {
            continue;
        }
        if *alive.lock().unwrap_or_else(PoisonError::into_inner) {
            // SAFETY: the lock keeps the child unreaped, so `pid` is the child.
            unsafe { libc::kill(pid, signal) };
        }
    }
}

fn wait(pid: libc::pid_t, alive: &Mutex<bool>, reap_orphans: bool) -> Ending {
    wait_without_reaping(pid, reap_orphans);
    let mut alive = alive.lock().unwrap_or_else(PoisonError::into_inner);
    *alive = false;
    let mut status = 0;
    loop {
        // SAFETY: `pid` is our child and `status` is a valid out pointer.
        let waited = unsafe { libc::waitpid(pid, &raw mut status, 0) };
        if waited == pid || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
    }
    Ending::from(ExitStatus::from_raw(status))
}

/// Returns when the child has ended, and leaves it a zombie. As PID 1 it
/// also reaps every other child that ends first.
fn wait_without_reaping(pid: libc::pid_t, reap_orphans: bool) {
    let (id_type, id) = if reap_orphans {
        (libc::P_ALL, 0)
    } else {
        (libc::P_PID, pid.cast_unsigned())
    };
    loop {
        // SAFETY: `info` is plain data that `waitid` fills.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out pointer.
        let waited =
            unsafe { libc::waitid(id_type, id, &raw mut info, libc::WEXITED | libc::WNOWAIT) };
        if waited != 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        // SAFETY: `waitid` succeeded with WEXITED, so `si_pid` is set.
        let ended = unsafe { info.si_pid() };
        if ended == pid {
            return;
        }
        // SAFETY: `ended` is an ended child of this process.
        unsafe { libc::waitpid(ended, std::ptr::null_mut(), 0) };
    }
}
