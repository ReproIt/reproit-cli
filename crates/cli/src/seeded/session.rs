//! One `docker exec` for all SQL scripts of a check (decision 356). Each exec
//! costs about 290 ms on Docker Desktop for Windows and 150 ms on a remote
//! engine, and a check ran 6 of them. The session runs each script as its own
//! client process in the container, so each keeps the exit status, the
//! output, and the error text of a client of its own.

use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use super::shared::{self, DONE};
use crate::error::CliError;

/// The first word of the line before the output of each script.
const MARK: &str = "reproit-session";
/// The most of the client's own error text that an error shows.
const ERROR_BYTES: u64 = 4096;
/// How long a closed session may take to end before the CLI kills it.
const END_WAIT: Duration = Duration::from_secs(2);

/// The shell loop in the container. Each request is a line with the byte
/// count of the script and the client's options, then the script. The reply
/// is a line with the exit status and the byte counts of the output and the
/// error text, then both. `q` ends the loop, because Docker 29 can keep the
/// input of `exec -i` open after the CLI closes it (decision 354).
fn script() -> String {
    format!(
        "while read -r n a && [ \"$n\" != q ]; do : > {used}; f=$(mktemp) o=$(mktemp) \
         e=$(mktemp); head -c \"$n\" > \"$f\"; \"$@\" $a < \"$f\" > \"$o\" 2> \"$e\"; s=$?; \
         printf '{MARK} %s %s %s\\n' \"$s\" $(wc -c < \"$o\") $(wc -c < \"$e\"); \
         cat \"$o\" \"$e\"; rm -f \"$f\" \"$o\" \"$e\"; done",
        used = shared::USED
    )
}

pub(super) struct Session {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    /// The session itself failed, not a script: the next script needs a new one.
    pub broken: bool,
}

impl Session {
    /// A session for `client`, a command line that `shared::exec` made, or
    /// `None` for a client that runs on this machine.
    pub fn start(client: &[OsString]) -> Option<Result<Session, CliError>> {
        let marked = client
            .get(6)
            .is_some_and(|mark| mark.to_string_lossy().contains(DONE));
        if !(marked && client.len() > 8 && client[1] == "exec") {
            return None;
        }
        let mut command = Command::new(&client[0]);
        command
            .args(&client[1..6])
            .arg(script())
            .arg("sh")
            .args(&client[8..]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let io = |e: std::io::Error| CliError::Replay(format!("cannot start the SQL session: {e}"));
        Some(command.spawn().map_err(io).and_then(|mut child| {
            let (input, output) = (child.stdin.take(), child.stdout.take());
            match input.zip(output) {
                Some((input, output)) => Ok(Session {
                    child,
                    input,
                    output: BufReader::new(output),
                    broken: false,
                }),
                None => Err(CliError::Replay("the SQL session has no pipes".into())),
            }
        }))
    }

    /// After a session broke: a new one, when a new exec that runs only
    /// `--version` works, else why it does not, as "container is not running".
    /// The script that was running is not run again.
    pub fn reopen(client: &[OsString], what: &str) -> (Option<Session>, Option<String>) {
        match Session::start(client) {
            None => (None, None),
            Some(Err(error)) => (None, Some(error.to_string())),
            Some(Ok(mut new)) => match new.run(&["--version"], "", what) {
                Ok(_) => (Some(new), None),
                Err(error) => (None, Some(error.to_string())),
            },
        }
    }

    /// Runs `script` with the client's `options` and gives its output, or
    /// its error text when it fails, as `what`.
    pub fn run(&mut self, options: &[&str], script: &str, what: &str) -> Result<String, CliError> {
        // The loop splits the options at spaces, so no option may hold one.
        if let Some(bad) = options
            .iter()
            .find(|o| o.is_empty() || o.contains(char::is_whitespace))
        {
            return Err(CliError::Replay(format!(
                "{what}: option {bad:?} has a space"
            )));
        }
        match self.exchange(options, script) {
            Ok(Some((0, out, _))) => Ok(out),
            Ok(Some((_, _, error))) => {
                Err(CliError::Replay(format!("{what} failed: {}", error.trim())))
            }
            broke => {
                // The client of the session said why, as "container is not running".
                self.broken = true;
                if super::super::app::wait_up_to(&mut self.child, END_WAIT).is_none() {
                    let _ = (self.child.kill(), self.child.wait());
                }
                let mut said = Vec::new();
                let stderr = self.child.stderr.take();
                let _ = stderr.map(|e| e.take(ERROR_BYTES).read_to_end(&mut said));
                let said = String::from_utf8_lossy(&said);
                let cause = broke
                    .err()
                    .map_or_else(|| "the session ended".into(), |e| e.to_string());
                Err(CliError::Replay(format!(
                    "{what} failed: {cause}: {}",
                    said.trim()
                )))
            }
        }
    }

    /// Sends one request and reads its reply: the status, the output, and
    /// the error text, or `None` when the session ended.
    fn exchange(
        &mut self,
        options: &[&str],
        script: &str,
    ) -> io::Result<Option<(i32, String, String)>> {
        let request = format!("{} {}\n{script}", script.len(), options.join(" "));
        self.input.write_all(request.as_bytes())?;
        self.input.flush()?;
        let mut line = String::new();
        self.output.read_line(&mut line)?;
        let Some((status, out, error)) = parse_reply(&line) else {
            return Ok(None);
        };
        let mut read = |bytes: u64| {
            let mut text = Vec::new();
            let taken = (&mut self.output).take(bytes).read_to_end(&mut text)?;
            let whole = u64::try_from(taken).is_ok_and(|taken| taken == bytes);
            let cut = io::Error::new(io::ErrorKind::UnexpectedEof, "the reply was cut");
            whole
                .then(|| String::from_utf8_lossy(&text).into_owned())
                .ok_or(cut)
        };
        Ok(Some((status, read(out)?, read(error)?)))
    }
}

/// The exit status and the byte counts of the output and the error text.
fn parse_reply(line: &str) -> Option<(i32, u64, u64)> {
    let mut words = line.split_whitespace();
    (words.next()? == MARK).then_some(())?;
    let reply = (
        words.next()?.parse().ok()?,
        words.next()?.parse().ok()?,
        words.next()?.parse().ok()?,
    );
    words.next().is_none().then_some(reply)
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.input.write_all(b"q\n");
        if super::super::app::wait_up_to(&mut self.child, END_WAIT).is_none() {
            let _ = (self.child.kill(), self.child.wait());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply line gives its status and sizes, and any other line is no reply.
    #[test]
    fn a_reply_line_is_read_exactly() {
        assert_eq!(parse_reply("reproit-session 0 12 0\n"), Some((0, 12, 0)));
        assert_eq!(parse_reply("reproit-session 3 0 41\n"), Some((3, 0, 41)));
        for line in [
            "",
            "sh: psql: not found\n",
            "reproit-session 0 1\n",
            "reproit-session 0 1 2 3",
        ] {
            assert_eq!(parse_reply(line), None, "{line}");
        }
    }

    /// The loop runs each script as its own client, keeps the status and the
    /// error text of each, and ends at `q`. Runs where `sh` runs, as in the
    /// container.
    #[cfg(unix)]
    #[test]
    fn each_script_gets_its_own_status_output_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let used = script().replace(shared::USED, &dir.path().join("used").display().to_string());
        let mut command = Command::new("sh");
        command.args(["-c", &used, "sh", "sh", "-c"]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let (input, output) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut session = Session {
            child,
            input,
            output: BufReader::new(output),
            broken: false,
        };
        // The client here is `sh -c`, and its option is the script it runs.
        let echo = session.run(&["cat"], "one\ntwo\n", "sh").unwrap();
        assert_eq!(echo, "one\ntwo\n");
        let failed = session.run(&["exit_7"], "", "sh").unwrap_err().to_string();
        assert!(failed.contains("sh failed"), "{failed}");
        assert_eq!(session.run(&["cat"], "", "sh").unwrap(), "");
        assert!(!session.broken);
        let spaced = session.run(&["a b"], "", "sh").unwrap_err().to_string();
        assert!(spaced.contains("space"), "{spaced}");
        drop(session);
    }
}
