pub const HOST_FAMILY: &str = "freebsd";

use std::time::Duration;

pub fn pause_process(process_id: u32, timeout: Duration) -> std::io::Result<()> {
    super::run_signal_command("kill", "-STOP", process_id, timeout)
}

pub fn resume_process(process_id: u32, timeout: Duration) -> std::io::Result<()> {
    super::run_signal_command("kill", "-CONT", process_id, timeout)
}
