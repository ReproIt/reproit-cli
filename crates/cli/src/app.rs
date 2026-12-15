//! The app as a child process. It runs in its own process group so that `reproit` can signal or
//! kill the app together with any workers it starts.

use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, Command};
use tokio::task::JoinHandle;

const READY_POLL: Duration = Duration::from_millis(50);
/// The stderr kept to explain a failed replay: enough for the last lines of a traceback.
const TAIL_BYTES: usize = 2048;
const TAIL_WAIT: Duration = Duration::from_millis(500);

/// Where the app's stdout goes. Replay keeps reproit's stdout clean for `--json` and MCP, and
/// keeps the tail of the app's stderr to explain a crash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Inherit,
    Stderr,
}

pub struct App {
    child: Child,
    group: Pid,
    tail: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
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
            command.stdout(Stdio::from(stderr)).stderr(Stdio::piped());
        }
        let mut child =
            command.spawn().with_context(|| format!("cannot start the app {program:?}"))?;
        let pid = child.id().context("the app exited at once")?;
        let group = Pid::from_raw(i32::try_from(pid).context("app pid out of range")?);
        let tail = Arc::default();
        let reader = child.stderr.take().map(|err| tokio::spawn(copy_tail(err, Arc::clone(&tail))));
        Ok(Self { child, group, tail, reader })
    }

    /// The last lines of the app's stderr, read until it closes or `TAIL_WAIT` passes.
    pub async fn tail(&mut self) -> String {
        if let Some(reader) = self.reader.take() {
            // A worker of the app can hold stderr open. Only its later lines are lost then.
            let _ = tokio::time::timeout(TAIL_WAIT, reader).await;
        }
        let tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let text = String::from_utf8_lossy(&tail);
        let lines: Vec<_> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
        lines[lines.len().saturating_sub(5)..].join("\n    ")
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

/// Copies the app's stderr to reproit's stderr and keeps its last `TAIL_BYTES`.
async fn copy_tail(mut from: ChildStderr, tail: Arc<Mutex<Vec<u8>>>) {
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        // The copy is for the user to watch. A closed stderr must not stop the tail.
        let _ = std::io::stderr().write_all(&buf[..n]);
        let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
        tail.extend_from_slice(&buf[..n]);
        let cut = tail.len().saturating_sub(TAIL_BYTES);
        tail.drain(..cut);
    }
}

/// The shell convention: the exit code, or 128 plus the signal number.
#[must_use]
pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().or_else(|| status.signal().map(|s| 128 + s)).unwrap_or(2)
}
