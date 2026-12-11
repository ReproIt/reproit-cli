//! Test containers carry the PID and the host name of the test process, as
//! `sdk-ts/test/servers.ts` does. The first container of a process removes
//! the containers of this host whose process has ended, as after a killed or
//! timed-out run. A container of a live process stays.

use std::process::{Command, Stdio};
use std::sync::Once;

const PID: &str = "reproit.test.pid";
const HOST: &str = "reproit.test.host";

/// `args`, a `docker run` command line, with the owner labels after `run`.
pub fn owned(args: &[&str]) -> Vec<String> {
    static SWEPT: Once = Once::new();
    let host = host();
    SWEPT.call_once(|| host.as_deref().into_iter().for_each(sweep));
    let mut line: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let mut labels = vec![format!("{PID}={}", std::process::id())];
    // With no host name the container is never swept: it may be another
    // host's.
    labels.extend(host.map(|host| format!("{HOST}={host}")));
    for label in labels.into_iter().rev() {
        line.splice(1..1, ["--label".to_owned(), label]);
    }
    line
}

fn host() -> Option<String> {
    let output = Command::new("hostname")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let name = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !name.is_empty()).then_some(name)
}

/// Removes the containers of `host` whose test process has ended.
fn sweep(host: &str) {
    let filter = format!("label={HOST}={host}");
    let format = format!("{{{{.ID}}}} {{{{.Label \"{PID}\"}}}}");
    let listed = Command::new("docker")
        .args(["ps", "-a", "--filter", &filter, "--format", &format])
        .stderr(Stdio::null())
        .output();
    let Ok(listed) = listed else {
        return;
    };
    for line in String::from_utf8_lossy(&listed.stdout).lines() {
        let Some((id, pid)) = line.trim().split_once(' ') else {
            continue;
        };
        if pid.parse::<u32>().is_ok() && !alive(pid) {
            let _ = Command::new("docker")
                .args(["rm", "-f", "-v", id])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// True unless `ps` says that no process has this PID. A `ps` that fails to
/// run counts as alive, so a live run never loses its container.
fn alive(pid: &str) -> bool {
    let ps = Command::new("ps")
        .args(["-p", pid])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    !matches!(ps, Ok(status) if !status.success())
}

/// Where this machine reaches a port that the engine publishes on its own
/// loopback: `REPROIT_TEST_DOCKER_ADDRESS`, else `127.0.0.1`. The engine of a
/// test VM can run on the VM host, whose loopback the VM reaches at another
/// address (decision 350).
pub fn address() -> String {
    std::env::var("REPROIT_TEST_DOCKER_ADDRESS").unwrap_or_else(|_| "127.0.0.1".to_owned())
}
