//! Seeded streams to a daemon on another machine (decision 340). Its
//! published ports are on its own loopback, so the CLI runs a relay in the
//! store's container with `exec -i`. The relay connects to the server's port
//! there and copies the stream both ways. The endpoint's own credentials
//! apply, and no port opens on a network.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use reproit_engine::bridge::{CONNECTIONS, Duplex, Fault, Limit, Store, pipe};

use super::reach::port;
use super::{Address, CliError, Local};

/// Bash copies through `/dev/tcp` and ends when either side ends, so a
/// server that closes its connection also closes the stream. `$0` is the port.
/// Each copy is `dd`: what busybox `cat` copies from a socket reaches the
/// CLI only when the relay ends (Docker 29). `dd` reads and writes plainly.
const BASH: &str = "exec 3<>/dev/tcp/127.0.0.1/\"$0\" || exit 1; exec 4<&0; dd bs=65536 <&3 \
                    2>/dev/null & dd bs=65536 <&4 >&3 2>/dev/null & wait -n; kill %1 %2 \
                    2>/dev/null; wait; exit 0";
/// The Redis image has no Bash, and busybox `nc` waits for its input after
/// the server closes. So `nc` only connects and runs `NC_COPY` on the socket.
/// `$0` is the port and `$1` the copy script.
const NC: &str = "exec 4<&0 5>&1; nc 127.0.0.1 \"$0\" -e sh -c \"$1\" || { echo \"no server \
                  at port $0\" >&2; exit 1; }";
/// Two copies, and the first that ends stops the other. Fd 4 and 5 are the
/// stream, and 0 and 1 the socket.
const NC_COPY: &str = "exec 6<&0; dd bs=65536 <&6 >&5 2>/dev/null & b=$!; trap \"kill $b \\${a:-} \
                       2>/dev/null\" CHLD; dd bs=65536 <&4 2>/dev/null & a=$!; wait; wait; exit 0";
/// How long a relay may take to end after its stream ended.
const ENDING: Duration = Duration::from_secs(2);
const MESSAGE_BYTES: u64 = 4096;

/// The relay of `store`: a program that its image has, with its arguments.
/// `postgres:<major>-alpine`, `mysql:8.4`, and `mongo` have Bash. `redis:7-alpine`
/// has busybox only.
pub(super) fn relay(store: Store) -> Vec<String> {
    let port = port(store).to_string();
    match store {
        Store::Redis => ["sh", "-c", NC, &port, NC_COPY].map(str::to_owned).into(),
        _ => ["bash", "-c", BASH, &port].map(str::to_owned).into(),
    }
}

/// A program of the image of `store` that connects once to its server and
/// ends, with no input. `NC` runs a script that ends at once on the socket.
fn connect(store: Store) -> Vec<String> {
    let port = port(store).to_string();
    match store {
        Store::Redis => ["sh", "-c", NC, &port, "exit 0"].map(str::to_owned).into(),
        _ => ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/\"$0\"", &port]
            .map(str::to_owned)
            .into(),
    }
}

/// The relay to the `store` server in `container` of `tool`.
#[derive(Clone, Debug)]
pub struct Exec {
    pub tool: String,
    pub container: String,
    pub store: Store,
}

impl fmt::Display for Exec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (port, container) = (port(self.store), &self.container);
        write!(f, "port {port} of container {container}")
    }
}

impl Exec {
    fn command(&self) -> Command {
        let mut command = Command::new(&self.tool);
        command
            .args(["exec", "-i", &self.container])
            .args(relay(self.store));
        command.stderr(Stdio::piped());
        command
    }

    /// The probe: `exec` with no `-i`, so its end does not wait for an input.
    fn probing(&self) -> Command {
        let mut command = Command::new(&self.tool);
        command
            .args(["exec", &self.container])
            .args(connect(self.store));
        command.stderr(Stdio::piped());
        command
    }

    /// Connects once and ends, with success only when it reached the server.
    /// At most `limit`. The probe is not the relay: under load, Docker 29
    /// sometimes kept the input of `exec -i` open after the CLI closed it, so
    /// a relay with no input waited for the server, which sends nothing
    /// first (decision 354).
    pub fn probe(&self, limit: Duration) -> io::Result<()> {
        let mut command = self.probing();
        let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).spawn()?;
        let status = ended_within(&mut child, limit);
        let Some(status) = status else {
            let _ = (child.kill(), child.wait());
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("no answer in {limit:?}"),
            ));
        };
        if status.success() {
            return Ok(());
        }
        Err(io::Error::other(failure(status, &mut child)))
    }

    /// Starts the relay of one stream. A relay that ends with an error
    /// records it in `fault` as a fault of `name`.
    pub fn open(&self, fault: Option<(Fault, String)>) -> io::Result<Relay> {
        let mut command = self.command();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (input, output) = (
            Mutex::new(child.stdin.take()),
            Mutex::new(child.stdout.take()),
        );
        let at = self.to_string();
        let child = Mutex::new(child);
        Ok(Relay(Arc::new(Process {
            child,
            input,
            output,
            fault,
            at,
        })))
    }
}

/// One relay process as a stream: its input and output.
pub struct Relay(Arc<Process>);

struct Process {
    child: Mutex<Child>,
    input: Mutex<Option<ChildStdin>>,
    output: Mutex<Option<ChildStdout>>,
    fault: Option<(Fault, String)>,
    at: String,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Read for Relay {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        lock(&self.0.output)
            .as_mut()
            .map_or(Ok(0), |output| output.read(buffer))
    }
}

impl Write for Relay {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut input = lock(&self.0.input);
        let input = input.as_mut().ok_or(ErrorKind::BrokenPipe)?;
        input.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `pipe` reads one clone and writes the other, each from its own thread,
/// and ends each direction from that thread, so no lock is held twice.
impl Duplex for Relay {
    fn split(&self) -> io::Result<Self> {
        Ok(Relay(Arc::clone(&self.0)))
    }

    fn end(&self, how: Shutdown) {
        match how {
            // The end of its input ends the relay.
            Shutdown::Write => drop(lock(&self.0.input).take()),
            _ => drop(lock(&self.0.output).take()),
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(PoisonError::into_inner);
        match ended_within(child, ENDING) {
            Some(status) if !status.success() => {
                let Some((fault, name)) = &self.fault else {
                    return;
                };
                let (at, failure) = (&self.at, failure(status, child));
                fault.record(format!("cannot reach the seeded {name} at {at}: {failure}"));
            }
            Some(_) => {}
            None => drop((child.kill(), child.wait())),
        }
    }
}

fn ended_within(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let started = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if started.elapsed() > limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How a relay that ended failed: its status and the start of its error output.
fn failure(status: ExitStatus, child: &mut Child) -> String {
    let mut text = String::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(MESSAGE_BYTES).read_to_string(&mut text);
    }
    match text.trim() {
        "" => format!("the relay ended with {status}"),
        text => format!("the relay ended with {status}: {text}"),
    }
}

/// Where a client on this machine reaches `address`. A relay gets a
/// loopback port in `kept` that forwards each connection through it, and
/// records each failure in `fault` as one of `name`.
pub(super) fn local(
    address: &Address,
    name: &'static str,
    fault: &Fault,
    kept: &mut Vec<Loopback>,
) -> Result<Local, CliError> {
    let exec = match address {
        Address::Unix(path) => return Ok(Local::Unix(path.clone())),
        Address::Tcp(at) => return Ok(Local::Tcp(at.clone())),
        Address::Exec(exec) => exec.clone(),
    };
    let loopback = Loopback::start(exec, name, fault.clone());
    let loopback =
        loopback.map_err(|e| CliError::io("a loopback port for [seeded] migrate", &e))?;
    let at = Local::Tcp(loopback.address.clone());
    kept.push(loopback);
    Ok(at)
}

/// A loopback port on this machine whose connections go through a relay,
/// at most `CONNECTIONS` at once. Dropping it closes the port.
pub(super) struct Loopback {
    address: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Loopback {
    fn start(exec: Exec, name: &'static str, fault: Fault) -> io::Result<Loopback> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name("reproit-seeded-loopback".into());
        let thread = thread.spawn(move || {
            let limit = Limit::default();
            for client in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let Ok(client) = client else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let Some(slot) = limit.take() else {
                    let text = format!("more than {CONNECTIONS} connections to the seeded {name}");
                    fault.record(format!("[seeded] migrate opened {text} at once"));
                    continue;
                };
                let broke = Some((fault.clone(), name.to_owned()));
                let piped = exec.open(broke.clone());
                if let Err(error) = piped.and_then(|relay| pipe(client, relay, slot, broke)) {
                    fault.record(format!("cannot reach the seeded {name}: {error}"));
                }
            }
        })?;
        let thread = Some(thread);
        Ok(Loopback {
            address,
            stop,
            thread,
        })
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // A connection wakes the accept, which then sees the stop.
        let _ = TcpStream::connect(&self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
