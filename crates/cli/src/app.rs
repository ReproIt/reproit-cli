//! The app as a child process. On Unix it runs in its own process group so that `reproit` can
//! signal or kill the app together with any workers it starts. On Windows a job object holds the
//! app and its workers and ends them when `reproit` ends. The app shares the console there, so
//! Ctrl+C reaches it directly.

#[cfg(unix)]
use std::io::IsTerminal;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use reproit_engine::Hider;

use crate::appenv::AppEnv;
#[cfg(unix)]
use nix::sys::signal::{SigSet, SigmaskHow, Signal, killpg, pthread_sigmask};
#[cfg(unix)]
use nix::unistd::{Pid, getpgrp, tcsetpgrp};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
#[cfg(windows)]
use win32job::{ExtendedLimitInfo, Job, JobError};

const READY_POLL: Duration = Duration::from_millis(50);
/// The stderr kept to explain a failed replay: enough for the last lines of a traceback.
const TAIL_BYTES: usize = 2048;
/// The longest line of the app that replay prints. A cut line could hold a part of a secret.
const MAX_LINE_BYTES: usize = 64 * 1024;
const TAIL_WAIT: Duration = Duration::from_millis(500);

/// Where the app's output goes. Replay keeps reproit's stdout clean for `--json` and MCP, and
/// keeps the tail of the app's stderr to explain a crash. `Terminal` (`--debug`) also gives the
/// app stdin and the terminal, so that pdb, gdb, and lldb can read keys.
#[derive(Clone, Debug)]
pub enum Output {
    Inherit,
    /// Both streams go to reproit's stderr, line by line and without the secrets of the capture.
    /// The replayed app gets the exact database replies, and a CI log keeps what it prints.
    Stderr(Arc<Hider>),
    Terminal,
    /// Nothing prints it.
    Discard,
}

/// A stop request that `reproit` passes on to the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Interrupt,
    Terminate,
}

pub struct App {
    child: Child,
    /// The app's process group. Windows has none.
    #[cfg(unix)]
    group: Pid,
    /// Closing the job ends every process in it.
    #[cfg(windows)]
    job: Option<Job>,
    tail: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
    /// The app's group is the terminal's foreground group until `kill` gives it back.
    #[cfg(unix)]
    terminal: bool,
}

impl App {
    /// # Errors
    /// `argv` is empty or the program cannot start.
    pub fn spawn(argv: &[String], dir: &Path, env: &AppEnv, out: &Output) -> Result<Self> {
        let Some((program, rest)) = argv.split_first() else {
            bail!(
                "no app command: run 'reproit init -- <your app command>' or set [app] command \
                 in .reproit/config.toml"
            );
        };
        #[cfg(unix)]
        let mut command = command(program, out);
        #[cfg(windows)]
        let mut command = Command::new(shim(program, dir).unwrap_or_else(|| program.into()));
        command
            .args(rest)
            .current_dir(dir)
            .envs(env.set.iter().map(|(k, v)| (k, v)))
            .stdin(if matches!(out, Output::Terminal) { Stdio::inherit() } else { Stdio::null() })
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        match out {
            Output::Stderr(_) => {
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
            }
            Output::Discard => {
                command.stdout(Stdio::null()).stderr(Stdio::null());
            }
            Output::Inherit | Output::Terminal => {}
        }
        for name in &env.unset {
            command.env_remove(name);
        }
        let mut child =
            command.spawn().with_context(|| format!("cannot start the app {program:?}"))?;
        #[cfg(unix)]
        let group = process_group_of(&child)?;
        #[cfg(windows)]
        let job = job_of(&mut child);
        let tail = Arc::default();
        let mut reader = None;
        if let Output::Stderr(hider) = out {
            if let Some(stdout) = child.stdout.take() {
                tokio::spawn(copy_lines(stdout, Arc::clone(hider), None));
            }
            let kept = Some(Arc::clone(&tail));
            let copy = |stderr| tokio::spawn(copy_lines(stderr, Arc::clone(hider), kept));
            reader = child.stderr.take().map(copy);
        }
        #[cfg(unix)]
        let terminal = matches!(out, Output::Terminal) && std::io::stdin().is_terminal();
        // Only the foreground group may read the terminal. An app that read it before this got
        // SIGTTIN and stopped, so it gets SIGCONT.
        #[cfg(unix)]
        if terminal {
            foreground(group).context("cannot give the app the terminal")?;
            let _ = killpg(group, Signal::SIGCONT);
        }
        Ok(Self {
            child,
            #[cfg(unix)]
            group,
            #[cfg(windows)]
            job,
            tail,
            reader,
            #[cfg(unix)]
            terminal,
        })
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
    pub async fn wait_ready(&mut self, port: u16, port_env: &str, timeout: Duration) -> Result<()> {
        // `tokio::time::timeout` takes a limit past the end of time (`--debug`) as none.
        let poll = async {
            while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
                if let Some(status) = self.child.try_wait()? {
                    bail!("the app exited before it listened on port {port}: {status}");
                }
                tokio::time::sleep(READY_POLL).await;
            }
            Ok(())
        };
        let late = || {
            anyhow!(
                "the app did not listen on port {port} within {} ms. Make the app listen on \
                 ${port_env}, or set [app] port_env or ready_timeout_ms.",
                timeout.as_millis()
            )
        };
        tokio::time::timeout(timeout, poll).await.map_err(|_| late())?
    }

    /// The stderr read so far, without waiting for more and without ending the reader.
    pub fn output_so_far(&self) -> String {
        let tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&tail).into_owned()
    }

    /// The exit status if the app exits in `grace`, or `None` when it still runs.
    ///
    /// # Errors
    /// The status cannot be read.
    pub async fn exit_within(&mut self, grace: Duration) -> Result<Option<ExitStatus>> {
        match tokio::time::timeout(grace, self.child.wait()).await {
            Ok(status) => Ok(Some(status?)),
            Err(_) => Ok(None),
        }
    }

    /// Passes `stop` on to the app.
    pub fn signal(&mut self, stop: Stop) {
        #[cfg(unix)]
        {
            let signal = match stop {
                Stop::Interrupt => Signal::SIGINT,
                Stop::Terminate => Signal::SIGTERM,
            };
            // The group may already be gone, which is the wanted end state.
            let _ = killpg(self.group, signal);
        }
        // The console already sent Ctrl+C to the app, so an interrupt needs nothing more. Windows
        // has no softer signal to send, so a terminate request ends the app.
        #[cfg(windows)]
        if stop == Stop::Terminate {
            self.end();
        }
    }

    /// # Errors
    /// The wait fails.
    pub async fn wait(&mut self) -> Result<ExitStatus> {
        Ok(self.child.wait().await?)
    }

    /// Ends the app and every process that it started.
    #[cfg(windows)]
    fn end(&mut self) {
        // The app may already be gone, which is the wanted end state.
        let _ = self.child.start_kill();
        drop(self.job.take());
    }

    /// Kills the app and its workers, and reaps the app.
    pub async fn kill(mut self) {
        #[cfg(unix)]
        let _ = killpg(self.group, Signal::SIGKILL);
        #[cfg(windows)]
        self.end();
        let _ = self.child.wait().await;
        #[cfg(unix)]
        if self.terminal {
            let _ = foreground(getpgrp());
        }
    }
}

/// Marks the argv of [`exec_tied`]. No user types it.
#[cfg(target_os = "linux")]
const TIED: &str = "--exec-tied-to";

/// The command that starts `program`. In record mode on Linux it goes through [`exec_tied`].
#[cfg(target_os = "linux")]
fn command(program: &str, out: &Output) -> Command {
    const SELF: &str = "/proc/self/exe";
    if !matches!(out, Output::Inherit) || !Path::new(SELF).exists() {
        return Command::new(program);
    }
    let mut command = Command::new(SELF);
    command.args([TIED, &std::process::id().to_string(), program]);
    command
}

/// A job that holds the app and ends with `reproit`. A launcher such as `uv run` starts the real
/// app as its own child, which would else keep running and hold the stderr of `reproit` open.
/// A process that the app starts before it is in the job stays outside. A launcher needs far
/// longer than that to start one. Without a job the app still runs, so recording fails open.
#[cfg(windows)]
fn job_of(child: &mut Child) -> Option<Job> {
    let handle = child.raw_handle()? as isize;
    let assign = || -> Result<Job, JobError> {
        let mut limits = ExtendedLimitInfo::new();
        let job = Job::create_with_limit_info(limits.limit_kill_on_job_close())?;
        job.assign_process(handle)?;
        Ok(job)
    };
    match assign() {
        Ok(job) => Some(job),
        // An app that has already exited cannot join a job. Its exit is reported later.
        Err(_) if matches!(child.try_wait(), Ok(Some(_))) => None,
        Err(err) => {
            eprintln!("reproit: processes that the app starts can outlive it: {err}");
            None
        }
    }
}

/// The `.cmd` or `.bat` file for a program such as `npm`, which Windows starts by name in a shell
/// but not here, where only an `.exe` is found. `None` when there is an `.exe` or no script.
#[cfg(windows)]
fn shim(program: &str, dir: &Path) -> Option<PathBuf> {
    if Path::new(program).extension().is_some() {
        return None;
    }
    let dirs: Vec<PathBuf> = if program.contains(['/', '\\']) {
        vec![dir.to_path_buf()]
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?).collect()
    };
    let find = |ext: &str| {
        dirs.iter().map(|d| d.join(format!("{program}.{ext}"))).find(|path| path.is_file())
    };
    if find("exe").is_some() {
        return None;
    }
    find("cmd").or_else(|| find("bat"))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn command(program: &str, _out: &Output) -> Command {
    Command::new(program)
}

/// The first step of the app process in record mode: `reproit --exec-tied-to <pid> <argv>...`
/// asks Linux for a SIGTERM when `reproit` dies, then becomes the app. Without it, an app whose
/// proxies died with `reproit` keeps running with dead ports, and no supervisor restarts it. It
/// is a step of its own because a hook between fork and exec needs unsafe code. Returns only
/// when `args` are other arguments, or with the exit code of a failed start.
#[cfg(target_os = "linux")]
#[must_use]
pub fn exec_tied(args: &[String]) -> Option<i32> {
    use std::os::unix::process::CommandExt;
    let [_, flag, parent, program, rest @ ..] = args else { return None };
    if flag != TIED {
        return None;
    }
    let tied = nix::sys::prctl::set_pdeathsig(Signal::SIGTERM);
    // `reproit` can die before the request above, and then no signal comes.
    if tied.is_ok() && nix::unistd::getppid().to_string() != *parent {
        return Some(crate::cli::EXIT_ERROR);
    }
    let err = std::process::Command::new(program).args(rest).exec();
    eprintln!("reproit: error: cannot start the app {program:?}: {err}");
    Some(crate::cli::EXIT_ERROR)
}

/// The app's process group: the child's pid, since the child leads its own group.
#[cfg(unix)]
fn process_group_of(child: &Child) -> Result<Pid> {
    let pid = child.id().context("the app exited at once")?;
    Ok(Pid::from_raw(i32::try_from(pid).context("app pid out of range")?))
}

/// Makes `group` the terminal's foreground group. A background process that does this gets
/// SIGTTOU, which would stop it, so this thread blocks SIGTTOU meanwhile.
#[cfg(unix)]
fn foreground(group: Pid) -> nix::Result<()> {
    let mut old = SigSet::empty();
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&Signal::SIGTTOU.into()), Some(&mut old))?;
    let set = tcsetpgrp(std::io::stdin(), group);
    pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&old), None)?;
    set
}

/// Copies the lines of `from` to reproit's stderr without the secrets that `hider` knows, and keeps
/// the last `TAIL_BYTES` of them in `tail`.
async fn copy_lines(
    mut from: impl AsyncRead + Unpin,
    hider: Arc<Hider>,
    tail: Option<Arc<Mutex<Vec<u8>>>>,
) {
    let mut lines = Lines::default();
    let mut buf = [0u8; 4096];
    loop {
        let read = from.read(&mut buf).await.unwrap_or(0);
        let Some(mut text) = (if read == 0 { lines.end() } else { lines.add(&buf[..read]) }) else {
            if read == 0 {
                return;
            }
            continue;
        };
        hider.text(&mut text);
        // The copy is for the user to watch. A closed stderr must not stop the tail.
        let _ = std::io::stderr().write_all(text.as_bytes());
        if let Some(tail) = &tail {
            let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
            tail.extend_from_slice(text.as_bytes());
            let cut = tail.len().saturating_sub(TAIL_BYTES);
            tail.drain(..cut);
        }
        if read == 0 {
            return;
        }
    }
}

/// Puts the parts of a stream together to whole lines.
#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
    /// The line is too long, and its rest is still to come.
    skipping: bool,
}

impl Lines {
    /// The whole lines that end in `bytes`.
    fn add(&mut self, bytes: &[u8]) -> Option<String> {
        let mut out = Vec::new();
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            let ends = part.ends_with(b"\n");
            if !self.skipping {
                self.pending.extend_from_slice(part);
                if self.pending.len() > MAX_LINE_BYTES {
                    self.pending.clear();
                    self.skipping = true;
                    out.extend_from_slice(b"[a line over 64 KiB is left out]\n");
                } else if ends {
                    out.append(&mut self.pending);
                }
            }
            self.skipping &= !ends;
        }
        (!out.is_empty()).then(|| String::from_utf8_lossy(&out).into_owned())
    }

    /// The last line, when no line break ends it.
    fn end(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.pending);
        (!rest.is_empty()).then(|| String::from_utf8_lossy(&rest).into_owned())
    }
}

/// The shell convention: the exit code, or 128 plus the signal number.
#[must_use]
pub fn exit_code(status: ExitStatus) -> i32 {
    status.code().or_else(|| killed_by(status).map(|s| 128 + s)).unwrap_or(2)
}

#[cfg(unix)]
fn killed_by(status: ExitStatus) -> Option<i32> {
    status.signal()
}

/// Windows ends a process with an exit code and never with a signal.
#[cfg(windows)]
fn killed_by(_status: ExitStatus) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use super::{Lines, MAX_LINE_BYTES};

    #[test]
    fn lines_come_whole_and_a_long_one_is_left_out() {
        let mut lines = Lines::default();
        assert_eq!(lines.add(b"pass"), None);
        assert_eq!(lines.add(b"word\nnext\nla").as_deref(), Some("password\nnext\n"));
        assert_eq!(lines.end().as_deref(), Some("la"));
        assert_eq!(lines.end(), None);
        let longest = [vec![b'a'; MAX_LINE_BYTES - 1], b"\n".to_vec()].concat();
        assert_eq!(lines.add(&longest).map(|text| text.len()), Some(MAX_LINE_BYTES));
        let left_out = lines.add(&vec![b'a'; MAX_LINE_BYTES + 1]);
        assert_eq!(left_out.as_deref(), Some("[a line over 64 KiB is left out]\n"));
        assert_eq!(lines.add(b"rest\nok\n").as_deref(), Some("ok\n"));
    }
}
