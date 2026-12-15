//! The app as a child process. It runs in its own process group so that `reproit` can signal or
//! kill the app together with any workers it starts.

use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::process::{Child, Command};

const READY_POLL: Duration = Duration::from_millis(50);

/// Where the app's stdout goes. Replay keeps reproit's stdout clean for `--json` and MCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Inherit,
    Stderr,
}

pub struct App {
    child: Child,
    group: Pid,
}

impl App {
    /// # Errors
    /// `argv` is empty or the program cannot start.
    pub fn spawn(
        argv: &[String],
        dir: &Path,
        env: &[(String, String)],
        out: Output,
    ) -> Result<Self> {
        let Some((program, rest)) = argv.split_first() else {
            bail!("no app command: set [app] command in .reproit/config.toml");
        };
        let mut command = Command::new(program);
        command
            .args(rest)
            .current_dir(dir)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        if out == Output::Stderr {
            let stderr = std::io::stderr().as_fd().try_clone_to_owned()?;
            command.stdout(Stdio::from(stderr));
        }
        let child = command.spawn().with_context(|| format!("cannot start the app {program:?}"))?;
        let pid = child.id().context("the app exited at once")?;
        let group = Pid::from_raw(i32::try_from(pid).context("app pid out of range")?);
        Ok(Self { child, group })
    }

    /// Waits until the app accepts TCP on `port`.
    ///
    /// # Errors
    /// The app exits first or `timeout` passes.
    pub async fn wait_ready(&mut self, port: u16, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait()? {
                bail!("the app exited before it listened on port {port}: {status}");
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("the app did not listen on port {port} within {} ms", timeout.as_millis());
            }
            tokio::time::sleep(READY_POLL).await;
        }
    }

    /// Sends `signal` to the app's process group.
    pub fn signal(&self, signal: Signal) {
        // The group may already be gone, which is the wanted end state.
        let _ = killpg(self.group, signal);
    }

    /// # Errors
    /// The wait fails.
    pub async fn wait(&mut self) -> Result<ExitStatus> {
        Ok(self.child.wait().await?)
    }

    /// Kills the whole process group and reaps the app.
    pub async fn kill(mut self) {
        self.signal(Signal::SIGKILL);
        let _ = self.child.wait().await;
    }
}

/// The shell convention: the exit code, or 128 plus the signal number.
#[must_use]
pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().or_else(|| status.signal().map(|s| 128 + s)).unwrap_or(2)
}
