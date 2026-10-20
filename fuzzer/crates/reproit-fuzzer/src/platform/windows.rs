use std::{
    io,
    process::{Command, Stdio},
    time::Duration,
};

pub const HOST_FAMILY: &str = "windows";

pub fn pause_process(process_id: u32, timeout: Duration) -> io::Result<()> {
    run_process_command("NtSuspendProcess", process_id, timeout)
}

pub fn resume_process(process_id: u32, timeout: Duration) -> io::Result<()> {
    run_process_command("NtResumeProcess", process_id, timeout)
}

fn run_process_command(operation: &str, process_id: u32, timeout: Duration) -> io::Result<()> {
    let declaration = concat!(
        "using System;using System.Runtime.InteropServices;",
        "public static class ReproItProcessControl{",
        "[DllImport(\"ntdll.dll\")]public static extern int ",
    );
    let script = format!(
        "$type=Add-Type -TypeDefinition '{declaration}{operation}(IntPtr handle);}}' \
         -PassThru;$process=[Diagnostics.Process]::GetProcessById({process_id}); \
         $status=$type::{operation}($process.Handle);if($status -ne 0){{exit 1}}"
    );
    super::run_status_command(
        Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &script,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        timeout,
    )
}
