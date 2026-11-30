//! Windows: the child shares the console, so a console event (Ctrl-C,
//! Ctrl-Break, close, shutdown) reaches it directly and the child decides.
//! The supervisor ignores the events, and a job object kills the child when
//! the supervisor itself is terminated.

// The console handler and the job object have no safe wrapper in the
// standard library. Each `unsafe` block states the invariant it relies on.
#![allow(unsafe_code)]

use std::io;
use std::os::windows::io::AsRawHandle as _;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};

use windows_sys::Win32::Foundation::TRUE;
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
use windows_sys::core::BOOL;

use super::Ending;
use crate::sandbox;

/// Installs the console handler. A handler, not the ignore flag, because
/// the ignore flag is inherited by the child.
pub fn prepare() {
    // SAFETY: `on_console_event` matches PHANDLER_ROUTINE and lives forever.
    unsafe {
        SetConsoleCtrlHandler(Some(on_console_event), TRUE);
    }
}

unsafe extern "system" fn on_console_event(event: u32) -> BOOL {
    if event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT {
        return TRUE;
    }
    // Close, log off, or shut down: returning ends the supervisor, and the
    // job object would then kill the child during its own shutdown. So this
    // thread waits until the main thread exits the process after the child
    // ends. Windows bounds the wait with its own timeout.
    loop {
        std::thread::park();
    }
}

/// Starts the child. The receiver gets its ending once.
pub fn spawn(command: &mut Command) -> io::Result<Receiver<Ending>> {
    let mut child = command.spawn()?;
    let job = sandbox::kill_on_close_job().ok().filter(|job| {
        // SAFETY: both handles are valid while `job` and `child` live.
        unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) != 0 }
    });
    if job.is_none() {
        eprintln!("reproit run: warning: the child is not in a job object");
    }
    // The job stays open until the supervisor exits.
    std::mem::forget(job);
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let ending = child.wait().map_or(Ending::Code(1), |status| {
            Ending::Code(status.code().unwrap_or(1))
        });
        let _ = sender.send(ending);
    });
    Ok(receiver)
}
