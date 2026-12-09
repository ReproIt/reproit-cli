//! The CLI reaches the seeded servers through socket folders and loopback
//! ports, so the daemon must run on this machine (decision 278, trial 28).

use std::io::ErrorKind;
use std::net::{IpAddr, TcpStream, ToSocketAddrs as _};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::{Address, CliError, output};

/// How long a ready server has to accept a connection from the CLI.
pub(super) const REACH_TIMEOUT: Duration = Duration::from_secs(5);
const CONTEXT: &str = "context inspect --format {{.Endpoints.docker.Host}}";
/// The name prefix of a seeded temporary folder, before the PID of its CLI.
const FOLDER: &str = "reproit-seeded-p";
const PID: &str = "reproit.seeded.pid";
const HOST: &str = "reproit.seeded.host";

/// Docker or Podman, when `images` allows containers and one runs. A Docker
/// daemon on another machine (`DOCKER_HOST`, else the current context) is an
/// error before any container starts.
pub(super) fn container_tool(images: bool) -> Result<Option<&'static str>, CliError> {
    if !images {
        sweep(None);
        return Ok(None);
    }
    let mut context = Command::new("docker");
    context.args(CONTEXT.split(' '));
    let host = std::env::var_os("DOCKER_HOST").filter(|host| !host.is_empty());
    let host = host.map(|host| host.to_string_lossy().into_owned());
    let endpoint = host.or_else(|| output(&mut context, "", "docker").ok());
    if let Some(endpoint) = endpoint.filter(|endpoint| is_remote(endpoint)) {
        return Err(CliError::Replay(format!(
            "seeded replay needs a Docker daemon on this machine, but Docker uses {}. \
             Seeded replay reaches its servers through local socket folders and loopback \
             ports, which a daemon on another machine does not share. Run reproit on the \
             Docker host, or point DOCKER_HOST at a local daemon",
            endpoint.trim()
        )));
    }
    let info = ["info", "--format", "{{.ServerVersion}}"];
    let runs = |tool: &&str| output(Command::new(tool).args(info), "", tool).is_ok();
    let tool = ["docker", "podman"].into_iter().find(runs);
    sweep(tool);
    Ok(tool)
}

/// The `run` arguments that mark a seeded container as this CLI's (decision 295).
pub(super) fn labels() -> Vec<String> {
    let pid = format!("{PID}={}", std::process::id());
    let labels = std::iter::once(pid).chain(host().map(|host| format!("{HOST}={host}")));
    labels.flat_map(|l| ["--label".to_owned(), l]).collect()
}

/// A temporary folder whose name holds the PID of this CLI.
pub(super) fn temp_dir() -> Result<tempfile::TempDir, CliError> {
    let prefix = format!("{FOLDER}{}-", std::process::id());
    let dir = tempfile::Builder::new().prefix(&prefix).tempdir();
    dir.map_err(|e| CliError::io("temporary directory", &e))
}

/// Removes what killed runs left: the temporary folders, and the containers of
/// this host with their volumes, whose CLI has ended. One whose CLI runs, or
/// cannot be checked, stays.
fn sweep(tool: Option<&str>) {
    let temp = std::env::temp_dir();
    for folder in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        let name = folder.file_name().to_string_lossy().into_owned();
        let pid = name.strip_prefix(FOLDER);
        let pid = pid.and_then(|rest| rest.split_once('-'));
        if pid.is_some_and(|(pid, _)| ended(pid)) {
            let _ = std::fs::remove_dir_all(folder.path());
        }
    }
    let (Some(tool), Some(host)) = (tool, host()) else {
        return;
    };
    let filter = format!("label={HOST}={host}");
    let format = format!("{{{{.ID}}}} {{{{.Label \"{PID}\"}}}}");
    let mut list = Command::new(tool);
    list.args(["ps", "-a", "--filter", &filter, "--format", &format]);
    for line in output(&mut list, "", tool).unwrap_or_default().lines() {
        if let Some((id, _)) = line.split_once(' ').filter(|(_, pid)| ended(pid)) {
            let _ = output(Command::new(tool).args(["rm", "-f", "-v", id]), "", tool);
        }
    }
}

/// True only when `ps` ran and found no process with this PID.
fn ended(pid: &str) -> bool {
    let mut ps = Command::new("ps");
    ps.args(["-p", pid]).stdout(Stdio::null());
    pid.parse::<u32>().is_ok() && ps.status().is_ok_and(|status| status.code() == Some(1))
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

/// Connects once to a ready server from the CLI. The server is ready, so
/// only a TCP connection can wait, and at most `REACH_TIMEOUT`.
pub(super) fn reach(server: &str, address: &Address) -> Result<(), CliError> {
    let (shown, error) = match address {
        #[cfg(unix)]
        Address::Unix(path) => (path.display().to_string(), UnixStream::connect(path).err()),
        #[cfg(not(unix))]
        Address::Unix(path) => (
            path.display().to_string(),
            Some(ErrorKind::Unsupported.into()),
        ),
        Address::Tcp(at) => (at.clone(), tcp(at).err()),
    };
    let Some(error) = error else { return Ok(()) };
    Err(CliError::Replay(format!(
        "the seeded {server} is ready, but the CLI cannot reach it at {shown}: {error}. The \
         CLI must run on the machine of the container daemon, and not in a container"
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

    /// A server that reports ready where the CLI cannot connect gives an
    /// error that names it and its address, within the timeout.
    #[test]
    #[cfg(unix)]
    fn an_unreachable_server_is_named_within_the_timeout() {
        // TEST-NET-1 (RFC 5737): no host answers, so a connection either
        // fails at once or waits for the timeout. A freed loopback port could
        // be taken by a parallel test.
        let closed = "192.0.2.1:9".to_owned();
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("mysqld.sock");
        let addresses = [
            ("MySQL", Address::Tcp(closed.clone()), closed),
            (
                "Redis",
                Address::Unix(gone.clone()),
                gone.display().to_string(),
            ),
        ];
        for (server, address, shown) in addresses {
            let started = std::time::Instant::now();
            let error = reach(server, &address).unwrap_err().to_string();
            let waited = started.elapsed();
            assert!(
                waited < REACH_TIMEOUT + Duration::from_secs(1),
                "{waited:?}"
            );
            let named =
                format!("the seeded {server} is ready, but the CLI cannot reach it at {shown}:");
            assert!(error.contains(&named), "{error}");
        }
    }
}
