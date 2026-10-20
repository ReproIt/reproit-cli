#[cfg(target_os = "freebsd")]
mod bsd;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "freebsd")]
pub use bsd::*;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(target_os = "windows")]
pub use windows::*;

#[cfg(not(any(
    target_os = "freebsd",
    target_os = "linux",
    target_os = "macos",
    target_os = "windows"
)))]
compile_error!("The native process adapter does not support this host.");

#[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "macos"))]
fn run_signal_command(
    program: &str,
    signal: &str,
    process_id: u32,
    timeout: std::time::Duration,
) -> std::io::Result<()> {
    run_status_command(
        std::process::Command::new(program).args([signal, &process_id.to_string()]),
        timeout,
    )
}

fn run_status_command(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<()> {
    use std::{io, thread, time::Instant};

    if timeout.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "The process control command reached its time limit.",
        ));
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io::Error::other("The process control deadline overflowed."))?;
    let mut child = command.spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other("The process control command failed."))
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "The process control command reached its time limit.",
            ));
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
}
