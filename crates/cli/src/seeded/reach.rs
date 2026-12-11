//! The container daemon of seeded replay and how the CLI reaches its servers
//! (decision 340). The CLI reads the endpoint as `docker` does. A local
//! daemon shares a socket folder or a loopback port. A daemon on another
//! machine shares neither, so each stream goes through `exec -i` of a relay
//! in the store's container (`relay`).

use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::net::{IpAddr, TcpStream, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use reproit_engine::bridge::Store;
use reproit_engine::serve::UnixStream;
use sha2::{Digest as _, Sha256};

use super::{Address, CliError, output, relay};

/// How long a ready server has to accept a connection from the CLI.
pub(super) const REACH_TIMEOUT: Duration = Duration::from_secs(5);
const CONTEXT: &str = "context inspect --format {{.Endpoints.docker.Host}}";
/// The name prefix of a seeded temporary folder, before the PID of its CLI.
const FOLDER: &str = "reproit-seeded-p";
const PID: &str = "reproit.seeded.pid";
const HOST: &str = "reproit.seeded.host";
/// Shown when neither the environment nor a context names an endpoint.
const DEFAULT_ENDPOINT: &str = "the default local socket";

/// How the CLI reaches the servers of a daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    /// A rootful daemon on this Linux machine: Unix sockets in a folder
    /// that the container mounts, with no network.
    Mount,
    /// A daemon on this machine that cannot share the CLI's folder: Docker
    /// Desktop, and a rootless daemon, whose server user cannot write the
    /// folder. Each server publishes a loopback port.
    Publish,
    /// A daemon on another machine: its published ports are on its own
    /// loopback, so each stream runs a relay in the container.
    Exec,
}

/// The container tool, its endpoint, the route to its servers, and the
/// containers of this host when the check began.
#[derive(Clone, Debug)]
pub(super) struct Daemon {
    pub tool: &'static str,
    pub endpoint: String,
    pub route: Route,
    listed: Vec<Listed>,
    listed_at: Instant,
}

/// How long the `ps` of a check says that a server runs.
const LISTED_FRESH: Duration = Duration::from_secs(5);

/// One container of this host in the `ps` of the check: the one `ps` takes the
/// place of `version`, `inspect`, and `port`, which cost about 290 ms each on
/// Docker Desktop for Windows (decision 355).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Listed {
    id: String,
    state: String,
    pid: String,
    shared: String,
    name: String,
    ports: String,
}

impl Daemon {
    /// The `run` arguments that let the CLI reach the `store` server of a
    /// container on a route other than `Mount`.
    pub fn expose(&self, run: &mut Command, store: Store) {
        match self.route {
            Route::Publish => drop(run.args(["-p", &format!("127.0.0.1::{}", port(store))])),
            // The relay connects inside the container, so it needs no network.
            Route::Exec => drop(run.args(["--network", "none"])),
            Route::Mount => {}
        }
    }

    /// The `run` arguments that let the CLI reach the `store` server: on the
    /// `Mount` route the socket folder `sockets` at `mount`, with no network.
    pub fn reachable(&self, run: &mut Command, store: Store, sockets: &Path, mount: &str) {
        if self.route != Route::Mount {
            return self.expose(run, store);
        }
        // `z` relabels the directory for SELinux hosts, so the container may
        // create its socket there. Other hosts ignore it.
        let volume = format!("{}:{mount}:z", sockets.display());
        run.args(["--network", "none", "-v", volume.as_str()]);
    }

    /// Where the CLI reaches the `store` server of a started container on a
    /// route other than `Mount`: the published port, or the relay.
    pub fn address(&self, container: &str, store: Store) -> Result<Address, CliError> {
        if self.route == Route::Exec {
            let (tool, container) = (self.tool.to_owned(), container.to_owned());
            return Ok(Address::Exec(relay::Exec {
                tool,
                container,
                store,
            }));
        }
        let listed = self.listed.iter().find(|listed| listed.name == container);
        if let Some(at) = listed.and_then(|listed| published(&listed.ports, port(store))) {
            return Ok(Address::Tcp(at));
        }
        let (mut query, port) = (Command::new(self.tool), format!("{}/tcp", port(store)));
        let text = output(query.args(["port", container, &port]), "", "port")?;
        let address = text.lines().next().unwrap_or_default().trim().to_owned();
        Ok(Address::Tcp(address))
    }

    /// Whether the container `name` runs: from the `ps` of the check when it
    /// ran then, else from `inspect`, because another run may have started it
    /// since. A server is never started again while it runs. A `ps` older
    /// than `LISTED_FRESH`, as after a wait for a slot, is not used: the
    /// server may have stopped at its idle time since.
    pub fn running(&self, name: &str) -> bool {
        let fresh = self.listed_at.elapsed() < LISTED_FRESH;
        let listed = self
            .listed
            .iter()
            .filter(|_| fresh)
            .find(|listed| listed.name == name);
        if listed.is_some_and(|listed| listed.state == "running") {
            return true;
        }
        let inspect = ["inspect", "--format", "{{.State.Running}}", name];
        output(Command::new(self.tool).args(inspect), "", "inspect")
            .is_ok_and(|state| state.trim() == "true")
    }
}

/// The host port that `ports` (as `ps` shows them) publishes for `port`.
fn published(ports: &str, port: u16) -> Option<String> {
    let suffix = format!("->{port}/tcp");
    let mut each = ports.split(", ");
    let found = each.find_map(|one| one.trim().strip_suffix(suffix.as_str()));
    found.filter(|at| !at.is_empty()).map(str::to_owned)
}

/// The port of the `store` server inside its container.
pub(super) fn port(store: Store) -> u16 {
    match store {
        Store::Postgres => 5432,
        Store::Mysql => 3306,
        Store::Redis => 6379,
        Store::Mongodb => 27017,
    }
}

/// Docker or Podman, when `images` allows containers and one runs, with its
/// endpoint and route. Else the end of the error: what the first tool that
/// is installed but does not answer said, as a stopped Docker Desktop.
pub(super) fn container_tool(images: bool) -> Result<Daemon, String> {
    sweep_folders();
    if !images {
        return Err(String::new());
    }
    // `ps` asks the server, so a tool whose endpoint does not answer gives way
    // to the next.
    let host = host();
    let mut silent = String::new();
    for tool in ["docker", "podman"] {
        let listed_at = Instant::now();
        let listed = match list(tool, host.as_deref()) {
            Ok(listed) => listed,
            Err(None) => continue,
            Err(Some(line)) => {
                if silent.is_empty() {
                    silent = format!(". {tool} was found but did not answer: {line:.200}");
                }
                continue;
            }
        };
        if host.is_some() {
            sweep(tool, &listed);
        }
        let endpoint = endpoint(tool);
        let linux = cfg!(target_os = "linux");
        let rootless = linux && !is_remote(&endpoint) && rootless(tool);
        let route = route(&endpoint, linux, rootless);
        let endpoint = Some(endpoint.trim().to_owned()).filter(|e| !e.is_empty());
        let endpoint = endpoint.unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned());
        return Ok(Daemon {
            tool,
            endpoint,
            route,
            listed,
            listed_at,
        });
    }
    Err(silent)
}

/// The containers of this host, or of any host when its name is unknown.
/// `Err(None)`: the tool is not installed. `Err(Some(line))`: what it said
/// when its endpoint did not answer.
fn list(tool: &str, host: Option<&str>) -> Result<Vec<Listed>, Option<String>> {
    let filter = host.map_or(format!("label={HOST}"), |host| {
        format!("label={HOST}={host}")
    });
    // Tabs between the fields: a label that a container lacks can show as `<no value>`.
    let format = format!(
        "{{{{.ID}}}}\t{{{{.State}}}}\t{{{{.Label \"{PID}\"}}}}\t{{{{.Label \"{}\"}}}}\t\
         {{{{.Names}}}}\t{{{{.Ports}}}}",
        super::shared::LABEL
    );
    let ps = ["ps", "-a", "--filter", &filter, "--format", &format];
    let out = match Command::new(tool).args(ps).stdin(Stdio::null()).output() {
        Ok(out) if out.status.success() => out,
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(None),
        ran => {
            let out = ran.map(|out| String::from_utf8_lossy(&out.stderr).into_owned());
            let said = out.unwrap_or_else(|error| error.to_string());
            return Err(Some(said.lines().next().unwrap_or_default().to_owned()));
        }
    };
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(parse_listed)
        .collect())
}

/// One line of `list`, with tabs between the fields.
fn parse_listed(line: &str) -> Option<Listed> {
    let mut fields = line.splitn(6, '\t');
    let mut next = || fields.next().map(str::to_owned);
    let (id, state, pid, shared, name) = (next()?, next()?, next()?, next()?, next()?);
    let ports = next().unwrap_or_default();
    Some(Listed {
        id,
        state,
        pid,
        shared,
        name,
        ports,
    })
}

/// The endpoint of `tool` as it reads it: `DOCKER_HOST`, else the current
/// context, for Docker, and `CONTAINER_HOST` for Podman. Empty for the
/// default local socket.
fn endpoint(tool: &str) -> String {
    let docker = tool == "docker";
    let variable = if docker {
        "DOCKER_HOST"
    } else {
        "CONTAINER_HOST"
    };
    let set = std::env::var_os(variable).filter(|host| !host.is_empty());
    let set = set.map(|host| host.to_string_lossy().into_owned());
    let context = || {
        let file = context_files(std::env::var_os("DOCKER_CONTEXT"), docker_config());
        file.or_else(|| output(Command::new(tool).args(CONTEXT.split(' ')), "", tool).ok())
    };
    set.or_else(|| context().filter(|_| docker))
        .unwrap_or_default()
}

/// The folder of the Docker client's configuration, as `docker` finds it.
fn docker_config() -> Option<PathBuf> {
    let set = std::env::var_os("DOCKER_CONFIG").filter(|dir| !dir.is_empty());
    set.map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".docker")))
}

/// The endpoint of the current Docker context, read from the files that
/// `docker context inspect` reads, without a process: `DOCKER_CONTEXT`, else
/// `currentContext` in `config.json`. Empty for the default context. `None`
/// when a file is not as expected, so the CLI asks `docker` itself.
fn context_files(set: Option<OsString>, config: Option<PathBuf>) -> Option<String> {
    let config = config?;
    let name = match set.filter(|name| !name.is_empty()) {
        Some(name) => name.into_string().ok()?,
        None => match std::fs::read(config.join("config.json")) {
            Ok(text) => {
                let json: serde_json::Value = serde_json::from_slice(&text).ok()?;
                let current = json.get("currentContext").map(serde_json::Value::as_str);
                current.unwrap_or(Some("")).map(str::to_owned)?
            }
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(_) => return None,
        },
    };
    if name.is_empty() || name == "default" {
        return Some(String::new());
    }
    let folder = hex::encode(Sha256::digest(name.as_bytes()));
    let meta = config
        .join("contexts")
        .join("meta")
        .join(folder)
        .join("meta.json");
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(meta).ok()?).ok()?;
    let host = json
        .pointer("/Endpoints/docker/Host")
        .map(serde_json::Value::as_str);
    host.unwrap_or(Some("")).map(str::to_owned)
}

/// The route to the servers of a daemon at `endpoint`.
fn route(endpoint: &str, linux: bool, rootless: bool) -> Route {
    if is_remote(endpoint) {
        Route::Exec
    } else if linux && !rootless {
        Route::Mount
    } else {
        Route::Publish
    }
}

/// A rootless daemon maps the CLI's user to root in the container, so a
/// server that runs as the CLI's user (decision 295) cannot write the folder.
fn rootless(tool: &str) -> bool {
    // Podman names it in `.Host`, Docker in `.SecurityOptions`: one call each.
    let format = if tool == "podman" {
        "{{.Host.Security.Rootless}}"
    } else {
        "{{.SecurityOptions}}"
    };
    let mut info = Command::new(tool);
    let said = output(info.args(["info", "--format", format]), "", tool).unwrap_or_default();
    said.trim() == "true" || said.contains("rootless")
}

/// The `run` arguments that mark a seeded container as this CLI's (decision 295).
pub(super) fn labels() -> Vec<String> {
    let pid = format!("{PID}={}", std::process::id());
    let labels = std::iter::once(pid).chain(host().map(|host| format!("{HOST}={host}")));
    labels.flat_map(|l| ["--label".to_owned(), l]).collect()
}

const KILLED: &str = "the engine killed the container (exit code 137), most often because it \
                      ran out of memory: give the engine more memory, or run fewer seeded \
                      checks at once";

/// Why the container `name` stopped, and its log, or `None` while it runs.
/// An exit by SIGKILL is most often the out-of-memory killer of a small engine.
pub(super) fn stopped(tool: impl AsRef<OsStr>, name: impl AsRef<OsStr>) -> Option<[String; 2]> {
    let format = "{{.State.Running}} {{.State.ExitCode}}";
    let state = ["inspect", "--format", format];
    let state = output(Command::new(&tool).args(state).arg(&name), "", "inspect");
    let reason = match state.unwrap_or_else(|e| e.to_string()).trim() {
        "false 137" => KILLED,
        state if state.starts_with("false") => "the container stopped",
        state if state.to_lowercase().contains("no such") => "the `--rm` container stopped",
        _ => return None,
    };
    let logs = Command::new(tool).arg("logs").arg(name).output().ok()?;
    let log = String::from_utf8_lossy(&logs.stdout) + String::from_utf8_lossy(&logs.stderr);
    Some([reason.to_owned(), log.into_owned()])
}

/// Images that refused the kernel of an engine, by endpoint, as mongo:8 on
/// Linux 6.19 to 7.0.13 (SERVER-121912): a process starts each there once.
static REFUSED: Mutex<Vec<[String; 2]>> = Mutex::new(Vec::new());

/// The `images` that did not refuse the kernel of the engine at `endpoint` in this process.
pub(super) fn accepted<'a>(endpoint: &str, images: &[&'a str]) -> Vec<&'a str> {
    let all = REFUSED.lock().unwrap_or_else(PoisonError::into_inner);
    let refused = |image: &str| all.iter().any(|[at, no]| at == endpoint && no == image);
    images.iter().copied().filter(|i| !refused(i)).collect()
}

/// Remembers that `image` refused the kernel of the engine at `endpoint`.
pub(super) fn refuse(endpoint: &str, image: &str) {
    let mut all = REFUSED.lock().unwrap_or_else(PoisonError::into_inner);
    all.push([endpoint.to_owned(), image.to_owned()]);
}

/// Lets each user write in `folder`: a server that runs as its own user makes
/// its socket there.
pub(super) fn open(folder: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o777))
    }
    #[cfg(not(unix))]
    std::fs::metadata(folder).map(drop)
}

/// A temporary folder whose name holds the PID of this CLI.
pub(super) fn temp_dir() -> Result<tempfile::TempDir, CliError> {
    let prefix = format!("{FOLDER}{}-", std::process::id());
    let dir = tempfile::Builder::new().prefix(&prefix).tempdir();
    dir.map_err(|e| CliError::io("temporary directory", &e))
}

/// Removes what killed runs left: the temporary folders, and the containers of
/// this host with their volumes, whose CLI has ended. One whose CLI runs, or
/// cannot be checked, stays. The host label keeps the containers of other
/// machines on a shared daemon. A shared server has no PID (decision 349):
/// it goes only once it stopped, as after its idle time.
fn sweep_folders() {
    let temp = std::env::temp_dir();
    for folder in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        let name = folder.file_name().to_string_lossy().into_owned();
        let pid = name.strip_prefix(FOLDER).and_then(|r| r.split_once('-'));
        if pid.is_some_and(|(pid, _)| ended(pid)) {
            let _ = std::fs::remove_dir_all(folder.path());
        }
    }
}

/// Removes the `listed` containers of this host whose CLI has ended, and the
/// stopped shared servers that no run leases or starts.
fn sweep(tool: &str, listed: &[Listed]) {
    for one in listed {
        let pid = one.pid.as_str();
        let stopped =
            matches!(pid, "" | "<no value>") && matches!(one.state.as_str(), "exited" | "dead");
        // A stopped shared server, only while no run leases or starts it.
        let idle = stopped.then(|| super::shared::idle(&one.shared)).flatten();
        if idle.is_some() || ended(pid) {
            let _ = output(
                Command::new(tool).args(["rm", "-f", "-v", &one.id]),
                "",
                tool,
            );
        }
    }
}

/// True only when `ps` ran and found no process with this PID.
#[cfg(unix)]
fn ended(pid: &str) -> bool {
    let mut ps = Command::new("ps");
    ps.args(["-p", pid]).stdout(Stdio::null());
    pid.parse::<u32>().is_ok() && ps.status().is_ok_and(|status| status.code() == Some(1))
}

/// True only when `tasklist` ran and listed no process with this PID.
/// Windows has no `ps`, so before this a killed run's containers and
/// folders stayed for good.
#[cfg(windows)]
fn ended(pid: &str) -> bool {
    let Ok(number) = pid.parse::<u32>() else {
        return false;
    };
    // From System32, never from PATH, as `key_file` runs `icacls`.
    let Some(root) = std::env::var_os("SystemRoot") else {
        return false;
    };
    let mut tasklist = Command::new(
        std::path::Path::new(&root)
            .join("System32")
            .join("tasklist.exe"),
    );
    let filter = format!("PID eq {number}");
    tasklist.args(["/FI", &filter, "/FO", "CSV", "/NH"]);
    let Ok(listed) = tasklist.stderr(Stdio::null()).output() else {
        return false;
    };
    // A listed process is a CSV line whose second field is the PID. With
    // none, tasklist prints an INFO line and also exits 0.
    let quoted = format!("\"{number}\"");
    let text = String::from_utf8_lossy(&listed.stdout);
    let listed_pid = |line: &str| line.split(',').nth(1) == Some(quoted.as_str());
    listed.status.success() && !text.lines().any(listed_pid)
}

fn host() -> Option<String> {
    let name = output(&mut Command::new("hostname"), "", "hostname").ok()?;
    Some(name.trim().to_owned()).filter(|name| !name.is_empty())
}

/// `unix://`, `npipe://`, and TCP to a loopback host are this machine.
/// Everything else, also a scheme that Docker may add later, is another.
fn is_remote(endpoint: &str) -> bool {
    let endpoint = endpoint.trim();
    let (scheme, rest) = endpoint.split_once("://").unwrap_or((endpoint, ""));
    let authority = rest.split('/').next().unwrap_or_default();
    let host = match authority.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => authority,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    match scheme {
        "" | "unix" | "npipe" => false,
        "tcp" | "http" | "https" => !loopback,
        _ => true,
    }
}

/// Connects once to a ready server from the CLI, through the route that the
/// app's streams take, at most `REACH_TIMEOUT`. `endpoint` is the daemon's.
pub(super) fn reach(server: &str, address: &Address, endpoint: &str) -> Result<(), CliError> {
    let (shown, error) = match address {
        Address::Unix(path) => (path.display().to_string(), UnixStream::connect(path).err()),
        Address::Tcp(at) => (at.clone(), tcp(at).err()),
        Address::Exec(exec) => (exec.to_string(), exec.probe(REACH_TIMEOUT).err()),
    };
    let Some(error) = error else { return Ok(()) };
    Err(CliError::Replay(format!(
        "the seeded {server} is ready, but the CLI cannot reach it at {shown} through the \
         container endpoint {endpoint}: {error}"
    )))
}

fn tcp(address: &str) -> std::io::Result<TcpStream> {
    let mut all = address.to_socket_addrs()?;
    let first = all.next().ok_or(ErrorKind::NotFound)?;
    TcpStream::connect_timeout(&first, REACH_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The leftover sweep removes only what a run that has ended left. On
    /// Windows `ended` was always false, so nothing was ever removed.
    #[test]
    fn only_a_process_that_has_ended_is_ended() {
        assert!(!ended(&std::process::id().to_string()));
        assert!(!ended("not a PID"));
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id().to_string();
        assert!(!ended(&pid) || child.try_wait().unwrap().is_some());
        child.wait().unwrap();
        assert!(ended(&pid), "PID {pid}");
    }

    #[test]
    fn each_scheme_loopback_host_and_context_is_classified() {
        let local = [
            "unix:///var/run/docker.sock",
            "npipe:////./pipe/docker_engine",
            "tcp://127.0.0.1:2375",
            "tcp://localhost:2375",
            "tcp://[::1]:2376",
            "https://127.0.0.2:2376/",
            // `docker context inspect` of a rootless daemon, with its newline.
            "unix:///run/user/1000/docker.sock\n",
            "",
        ];
        for endpoint in local {
            assert!(!is_remote(endpoint), "{endpoint}");
        }
        let remote = [
            "ssh://nobody@unreachable.invalid",
            "ssh://deploy@builder\n",
            "tcp://10.0.0.5:2375",
            "tcp://docker.example:2376",
            "tcp://[2001:db8::1]:2376",
            "http://192.168.1.2:2375",
            "fd://",
            "/var/run/docker.sock",
        ];
        for endpoint in remote {
            assert!(is_remote(endpoint), "{endpoint}");
        }
    }

    /// Decision 340: a remote endpoint runs a relay in each container, and
    /// a local one mounts the socket folder only on Linux with a rootful
    /// daemon. Before, a remote endpoint stopped seeded replay.
    #[test]
    fn each_endpoint_form_has_its_route() {
        let forms = [
            ("unix:///var/run/docker.sock", true, false, Route::Mount),
            ("", true, false, Route::Mount),
            ("tcp://127.0.0.1:2375", true, false, Route::Mount),
            // Rootless Docker and Podman: the server user cannot write the folder.
            (
                "unix:///run/user/1000/docker.sock",
                true,
                true,
                Route::Publish,
            ),
            (
                "unix:///run/user/1000/podman/podman.sock",
                true,
                true,
                Route::Publish,
            ),
            // Docker Desktop on macOS, and Windows.
            ("unix:///var/run/docker.sock", false, false, Route::Publish),
            (
                "npipe:////./pipe/docker_engine",
                false,
                false,
                Route::Publish,
            ),
            ("ssh://deploy@builder", true, false, Route::Exec),
            ("ssh://deploy@builder", false, false, Route::Exec),
            ("tcp://10.0.0.5:2376", true, false, Route::Exec),
            ("tcp://docker.example:2376", false, true, Route::Exec),
        ];
        for (endpoint, linux, rootless, expected) in forms {
            assert_eq!(route(endpoint, linux, rootless), expected, "{endpoint}");
        }
    }

    /// Each store's container port, and its relay: Bash where the image has
    /// it, busybox `nc` in `redis:7-alpine`.
    #[test]
    fn each_store_has_its_port_and_relay() {
        let stores = [
            (Store::Postgres, 5432, "bash"),
            (Store::Mysql, 3306, "bash"),
            (Store::Mongodb, 27017, "bash"),
            (Store::Redis, 6379, "sh"),
        ];
        for (store, expected, program) in stores {
            assert_eq!(port(store), expected);
            let relay = relay::relay(store);
            assert_eq!((relay[0].as_str(), relay[1].as_str()), (program, "-c"));
            assert_eq!(relay[3], expected.to_string(), "{store:?}");
            assert!(relay[2].contains("127.0.0.1"), "{store:?}");
        }
        assert!(relay::relay(Store::Redis)[2].contains("nc 127.0.0.1"));
        assert!(relay::relay(Store::Postgres)[2].contains("/dev/tcp/127.0.0.1/"));
    }

    /// A server that reports ready where the CLI cannot connect gives an
    /// error that names it, its address, and the endpoint, within the timeout.
    #[test]
    fn an_unreachable_server_is_named_within_the_timeout() {
        // TEST-NET-1 (RFC 5737): no host answers, so a connection either
        // fails at once or waits for the timeout. A freed loopback port could
        // be taken by a parallel test.
        let closed = "192.0.2.1:9".to_owned();
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("mysqld.sock");
        // A relay whose tool is not there fails at once.
        let exec = relay::Exec {
            tool: dir.path().join("no-docker").display().to_string(),
            container: "c".into(),
            store: Store::Redis,
        };
        let addresses = [
            ("MySQL", Address::Tcp(closed.clone()), closed),
            (
                "Redis",
                Address::Unix(gone.clone()),
                gone.display().to_string(),
            ),
            (
                "Redis",
                Address::Exec(exec),
                "port 6379 of container c".into(),
            ),
        ];
        for (server, address, shown) in addresses {
            let started = std::time::Instant::now();
            let error = reach(server, &address, "ssh://builder")
                .unwrap_err()
                .to_string();
            let waited = started.elapsed();
            assert!(
                waited < REACH_TIMEOUT + Duration::from_secs(1),
                "{waited:?}"
            );
            let named = format!(
                "the seeded {server} is ready, but the CLI cannot reach it at {shown} through \
                 the container endpoint ssh://builder:"
            );
            assert!(error.contains(&named), "{error}");
        }
    }

    /// A `ps` line gives the container's fields, with the ports last, and
    /// the published port of a store comes from them (decision 355).
    #[test]
    fn a_listed_container_gives_its_state_and_published_port() {
        let line = "3f2a\trunning\t<no value>\t9c1e\treproit-seeded-9c1e-0\t\
                    127.0.0.1:55001->5432/tcp, 127.0.0.1:55002->6379/tcp";
        let listed = parse_listed(line).unwrap();
        assert_eq!(listed.name, "reproit-seeded-9c1e-0");
        assert_eq!(listed.state, "running");
        assert_eq!(
            published(&listed.ports, 5432).as_deref(),
            Some("127.0.0.1:55001")
        );
        assert_eq!(
            published(&listed.ports, 6379).as_deref(),
            Some("127.0.0.1:55002")
        );
        assert_eq!(published(&listed.ports, 3306), None);
        let stopped = parse_listed("3f2a\texited\t41\t\treproit-seeded-p41-postgres\t").unwrap();
        assert_eq!((stopped.ports.as_str(), stopped.pid.as_str()), ("", "41"));
        assert_eq!(parse_listed("3f2a\trunning"), None);
    }

    /// The endpoint of the current context comes from the files that
    /// `docker context inspect` reads, and a file that is not as expected
    /// leaves it to `docker` (decision 355).
    #[test]
    fn the_context_endpoint_is_read_from_the_docker_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = Some(dir.path().to_owned());
        // No config.json: the default context.
        assert_eq!(context_files(None, config.clone()).as_deref(), Some(""));
        std::fs::write(dir.path().join("config.json"), r#"{"auths": {}}"#).unwrap();
        assert_eq!(context_files(None, config.clone()).as_deref(), Some(""));
        let named = r#"{"currentContext": "desktop-linux"}"#;
        std::fs::write(dir.path().join("config.json"), named).unwrap();
        // The meta folder of the context is not there: ask docker.
        assert_eq!(context_files(None, config.clone()), None);
        let folder = hex::encode(Sha256::digest(b"desktop-linux"));
        let meta = dir.path().join("contexts/meta").join(folder);
        std::fs::create_dir_all(&meta).unwrap();
        let host = r#"{"Name": "desktop-linux", "Endpoints": {"docker":
            {"Host": "npipe:////./pipe/dockerDesktopLinuxEngine"}}}"#;
        std::fs::write(meta.join("meta.json"), host).unwrap();
        let read = context_files(None, config.clone());
        assert_eq!(
            read.as_deref(),
            Some("npipe:////./pipe/dockerDesktopLinuxEngine")
        );
        // DOCKER_CONTEXT wins over config.json.
        let default = context_files(Some("default".into()), config.clone());
        assert_eq!(default.as_deref(), Some(""));
        std::fs::write(dir.path().join("config.json"), "{not json").unwrap();
        assert_eq!(context_files(None, config), None);
    }
}
