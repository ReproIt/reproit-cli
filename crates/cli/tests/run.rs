//! `reproit run` against small child programs: the exit code and stop
//! requests pass through the supervisor.

use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(20);

fn supervisor(child: &[&str], journal: &tempfile::TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reproit"));
    command
        .arg("run")
        .arg("--")
        .args(child)
        .current_dir(journal.path())
        .env("REPROIT_JOURNAL_DIR", journal.path());
    command
}

fn exit_code(child: &[&str]) -> i32 {
    let journal = tempfile::tempdir().unwrap();
    let status = supervisor(child, &journal).status().unwrap();
    status.code().expect("the supervisor exits with a code")
}

/// Starts the supervisor and returns after the child printed `ready`.
fn start_ready(command: &mut Command) -> Child {
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let mut reader = BufReader::new(child.stdout.as_mut().unwrap());
    let mut ready = false;
    for _ in 0..20 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 {
            break;
        }
        ready = line.trim() == "ready";
        if ready {
            break;
        }
    }
    if !ready {
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("the child did not print ready");
    }
    child
}

fn wait_code(child: &mut Child) -> i32 {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code().expect("the supervisor exits with a code");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    panic!("the supervisor did not exit");
}

#[cfg(unix)]
mod unix {
    use super::*;

    fn sh(script: &str) -> Vec<&str> {
        vec!["sh", "-c", script]
    }

    #[test]
    fn the_supervisor_leaves_the_setup_warnings_to_the_app() {
        // With no public key and no redaction key, the app prints one line
        // for each. The supervisor reads the same settings and printed them
        // a second time.
        let journal = tempfile::tempdir().unwrap();
        let output = supervisor(&sh("exit 0"), &journal)
            .env_remove("REPROIT_REDACT_KEY")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("public_key is not set"), "{stderr}");
        assert!(!stderr.contains("REPROIT_REDACT_KEY"), "{stderr}");
    }

    #[test]
    fn the_exit_code_passes_through() {
        assert_eq!(exit_code(&sh("exit 0")), 0);
        assert_eq!(exit_code(&sh("exit 1")), 1);
        assert_eq!(exit_code(&sh("exit 42")), 42);
    }

    #[test]
    fn a_child_killed_by_a_signal_gives_128_plus_the_signal() {
        assert_eq!(exit_code(&sh("kill -KILL $$")), 137);
        assert_eq!(exit_code(&sh("kill -SEGV $$")), 128 + 11);
    }

    /// The child gets a new journal key from each supervisor (decision
    /// 176), also when the environment of the supervisor has one.
    #[test]
    fn each_supervisor_gives_its_child_a_new_journal_key() {
        let key = |given: &str| {
            let journal = tempfile::tempdir().unwrap();
            let script = sh(r#"printf %s "$REPROIT_JOURNAL_KEY" > key"#);
            let status = supervisor(&script, &journal)
                .env("REPROIT_JOURNAL_KEY", given)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(0));
            std::fs::read_to_string(journal.path().join("key")).unwrap()
        };
        let (first, second) = (key(&"ab".repeat(32)), key(""));
        for value in [&first, &second] {
            assert_eq!(value.len(), 64, "{value}");
            assert!(value.bytes().all(|b| b.is_ascii_hexdigit()), "{value}");
        }
        assert_ne!(first, second);
        assert_ne!(first, "ab".repeat(32));
    }

    #[test]
    fn a_missing_program_gives_127() {
        assert_eq!(exit_code(&["/nonexistent/reproit-test-program"]), 127);
    }

    #[test]
    fn signals_pass_through_to_the_child() {
        for (signal, code) in [("TERM", 10), ("INT", 11), ("USR1", 12), ("HUP", 13)] {
            let journal = tempfile::tempdir().unwrap();
            let script =
                format!("trap 'exit {code}' {signal}; echo ready; while :; do sleep 0.02; done");
            let mut child = start_ready(&mut supervisor(&sh(&script), &journal));
            let sent = Command::new("kill")
                .arg(format!("-{signal}"))
                .arg(child.id().to_string())
                .status()
                .unwrap();
            assert!(sent.success());
            assert_eq!(wait_code(&mut child), code, "SIG{signal}");
        }
    }

    #[test]
    fn a_child_ended_by_a_forwarded_signal_gives_128_plus_the_signal() {
        let journal = tempfile::tempdir().unwrap();
        let script = sh("echo ready; while :; do sleep 0.02; done");
        let mut child = start_ready(&mut supervisor(&script, &journal));
        Command::new("kill")
            .arg(child.id().to_string())
            .status()
            .unwrap();
        assert_eq!(wait_code(&mut child), 143);
    }

    /// Trial 8: the app ran on with no supervisor after a `SIGKILL` of it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_killed_supervisor_takes_the_child_with_it() {
        let journal = tempfile::tempdir().unwrap();
        let pid_file = journal.path().join("child.pid");
        let script = format!(
            "echo $$ > {}; echo ready; while :; do sleep 0.02; done",
            pid_file.display()
        );
        let mut supervisor = start_ready(&mut supervisor(&sh(&script), &journal));
        let child = std::fs::read_to_string(&pid_file).unwrap();
        supervisor.kill().unwrap();
        supervisor.wait().unwrap();
        let stat_path = format!("/proc/{}/stat", child.trim());
        // Gone, or a zombie that its new parent has not reaped yet.
        let ended = || std::fs::read_to_string(&stat_path).map_or(true, |s| s.contains(") Z "));
        let start = Instant::now();
        while !ended() && start.elapsed() < DEADLINE {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ended(), "the child outlived the supervisor");
    }
}

#[cfg(windows)]
mod windows {
    #![allow(unsafe_code)]

    use std::os::windows::process::CommandExt as _;

    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

    use super::*;

    #[test]
    fn the_exit_code_passes_through() {
        assert_eq!(exit_code(&["cmd", "/C", "exit 0"]), 0);
        assert_eq!(exit_code(&["cmd", "/C", "exit 1"]), 1);
        assert_eq!(exit_code(&["cmd", "/C", "exit 42"]), 42);
        // A full 32-bit NTSTATUS code passes through unchanged.
        assert_eq!(
            exit_code(&["cmd", "/C", "exit -1073741819"]),
            -1_073_741_819
        );
    }

    #[test]
    fn a_missing_program_gives_127() {
        assert_eq!(
            exit_code(&["C:\\nonexistent\\reproit-test-program.exe"]),
            127
        );
    }

    const CHILD_ENV: &str = "REPROIT_TEST_CHILD";

    /// The child for the Ctrl-Break test: this test binary again, running
    /// only this function. It has no console handler of its own, so Windows
    /// ends it with `STATUS_CONTROL_C_EXIT` on Ctrl-Break.
    #[test]
    fn child_waits_for_ctrl_break() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        println!("ready");
        std::thread::sleep(DEADLINE);
        std::process::exit(5);
    }

    /// Ctrl-Break reaches the child through the shared console. The
    /// supervisor ignores it and returns the child's exit code.
    #[test]
    fn ctrl_break_reaches_the_child_and_not_the_supervisor() {
        let journal = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let child_argv = [
            exe.to_str().unwrap(),
            "--exact",
            "windows::child_waits_for_ctrl_break",
            "--nocapture",
        ];
        let mut command = supervisor(&child_argv, &journal);
        command
            .env(CHILD_ENV, "1")
            .creation_flags(CREATE_NEW_PROCESS_GROUP);
        let mut child = start_ready(&mut command);
        // SAFETY: the group ID is the supervisor's PID, the leader of the new
        // process group that the child joined.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
        assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
        let code = wait_code(&mut child);
        assert_ne!(code, 5, "the child did not see Ctrl-Break");
        assert_eq!(code.cast_unsigned(), 0xC000_013A, "STATUS_CONTROL_C_EXIT");
    }
}
