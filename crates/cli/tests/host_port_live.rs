//! A real app on real Postgres, `MariaDB`, and Redis servers, with only host and port variables.
//! It records from the shell and replays from the shell, from a clean shell, and from `.env`.
//! The servers stay up, and a counter in front of each one proves that replay never connects.

// The containers are Linux images.
#![cfg(not(windows))]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

mod common;
use common::{reproit, text};

const PASSWORD: &str = "s3cret-pair";

fn docker(args: &[&str]) -> std::process::Output {
    Command::new("docker").args(args).output().expect("docker must be installed")
}

fn docker_available() -> bool {
    let info = Command::new("docker").args(["info", "--format", "{{.ServerVersion}}"]).output();
    if info.is_ok_and(|out| out.status.success()) {
        return true;
    }
    assert!(std::env::var_os("CI").is_none(), "host_port_live: Docker is required in CI");
    eprintln!("SKIPPED host_port_live: Docker is not available");
    false
}

/// A container that stops on drop. `REPROIT_TEST_PREFIX` sets the start of its name.
struct Container {
    name: String,
    port: u16,
}

impl Container {
    fn run(kind: &str, port: u16, args: &[&str], ready: &[&str]) -> Self {
        let prefix = std::env::var("REPROIT_TEST_PREFIX").unwrap_or_else(|_| "reproit-".into());
        let name = format!("{prefix}pair-{kind}-{}", std::process::id());
        let publish = format!("127.0.0.1::{port}");
        let run = ["run", "-d", "--rm", "--name", &name, "-p", &publish];
        let out = docker(&[&run[..], args].concat());
        assert!(out.status.success(), "{}", text(&out));
        let mut container = Self { name, port: 0 };
        let mapped = text(&docker(&["port", &container.name, &format!("{port}/tcp")]));
        let mapped = mapped.trim().rsplit(':').next().unwrap();
        container.port = mapped.parse().unwrap();
        let end = Instant::now() + Duration::from_secs(90);
        let probe = [&["exec", &container.name][..], ready].concat();
        while !docker(&probe).status.success() {
            assert!(Instant::now() < end, "{kind} did not start");
            std::thread::sleep(Duration::from_millis(300));
        }
        container
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = docker(&["stop", "-t", "1", &self.name]);
    }
}

/// The real server as the app knows it. It counts each connection and passes the bytes on.
struct Counted {
    port: u16,
    count: Arc<AtomicUsize>,
}

impl Counted {
    fn new(to: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                seen.fetch_add(1, Ordering::SeqCst);
                let server = TcpStream::connect(("127.0.0.1", to)).unwrap();
                let ends =
                    [(client.try_clone().unwrap(), server.try_clone().unwrap()), (server, client)];
                for (mut from, mut into) in ends {
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut into);
                        let _ = into.shutdown(std::net::Shutdown::Write);
                    });
                }
            }
        });
        Self { port, count }
    }

    fn connections(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
}

/// A Python with the drivers of the app.
fn python() -> PathBuf {
    let venv = Path::new(env!("CARGO_TARGET_TMPDIR")).join("host-port-venv");
    let python = venv.join("bin/python");
    let uv = |args: &[&str]| {
        let out = Command::new("uv").args(args).output().expect("this test needs uv");
        assert!(out.status.success(), "{}", text(&out));
    };
    if !python.exists() {
        uv(&["venv", "--quiet", venv.to_str().unwrap()]);
    }
    uv(&[
        "pip",
        "install",
        "--quiet",
        "--python",
        python.to_str().unwrap(),
        "psycopg[binary]>=3.2",
        "pymysql",
        "redis>=5",
        "python-dotenv",
    ]);
    python
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Records one failed request of the app that runs with `env`.
fn record(dir: &Path, env: &[(&str, &str)]) -> String {
    let port = free_port();
    let mut proxy = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .arg("proxy")
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .envs(env.iter().copied())
        .env("PORT", port.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    let mut stream = loop {
        if let Ok(stream) = TcpStream::connect(("127.0.0.1", port)) {
            break stream;
        }
        assert!(proxy.try_wait().unwrap().is_none() && Instant::now() < end, "no app");
        std::thread::sleep(Duration::from_millis(100));
    };
    stream.write_all(b"GET /order HTTP/1.1\r\nhost: app\r\nconnection: close\r\n\r\n").unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    let out = proxy.wait_with_output().unwrap();
    let said = text(&out);
    assert!(answer.ends_with("42 42 hello"), "{answer}\n{said}");
    assert!(!said.contains(PASSWORD), "{said}");
    let captures = std::fs::read_dir(dir.join(".reproit/captures")).unwrap();
    let mut ids = captures.filter_map(|entry| {
        let name = entry.unwrap().file_name().into_string().unwrap();
        name.strip_suffix(".cap").map(str::to_owned)
    });
    ids.next().unwrap_or_else(|| panic!("no capture: {said}"))
}

/// Replays and requires the same failure with no upstream socket.
fn replay(dir: &Path, env: &[(&str, &str)], args: &[&str]) {
    let out = reproit(dir, env, &[args, &["--json"]].concat());
    let said = text(&out);
    assert!(!said.contains(PASSWORD), "{said}");
    let line = String::from_utf8_lossy(&out.stdout);
    let report: Value = serde_json::from_str(line.trim()).unwrap_or_else(|_| panic!("{said}"));
    assert_eq!(
        (&report["result"], &report["upstream_sockets"]),
        (&"still_fails".into(), &0.into()),
        "{said}"
    );
}

#[test]
fn an_app_with_host_and_port_variables_records_and_replays_offline() {
    if !docker_available() {
        return;
    }
    let password = |name: &str| format!("{name}={PASSWORD}");
    let (pg_pass, my_pass) = (password("POSTGRES_PASSWORD"), password("MARIADB_ROOT_PASSWORD"));
    let ping = format!("-p{PASSWORD}");
    let postgres = Container::run(
        "postgres",
        5432,
        &["-e", &pg_pass, "postgres:17-alpine"],
        &["pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
    );
    let mysql = Container::run(
        "mariadb",
        3306,
        &["-e", &my_pass, "mariadb:11.4"],
        &["mariadb-admin", "ping", "-h127.0.0.1", "-uroot", &ping],
    );
    let redis = Container::run("redis", 6379, &["redis:7-alpine"], &["redis-cli", "ping"]);
    let servers = [postgres.port, mysql.port, redis.port].map(Counted::new);
    let [pg, my, rd] = servers.each_ref().map(|server| server.port.to_string());

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("app.py"), include_str!("host_port/app.py")).unwrap();
    let python = python();
    let init = reproit(dir, &[], &["init", "--", python.to_str().unwrap(), "app.py"]);
    assert!(init.status.success(), "{}", text(&init));
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/python/src");
    let sdk = ("PYTHONPATH", sdk.to_str().unwrap());
    let vars = [
        ("PGHOST", "127.0.0.1"),
        ("PGPORT", pg.as_str()),
        ("PGUSER", "postgres"),
        ("PGPASSWORD", PASSWORD),
        ("PGDATABASE", "postgres"),
        ("DB_CONNECTION", "mysql"),
        ("DB_HOST", "localhost"),
        ("DB_PORT", my.as_str()),
        ("MYSQL_PASSWORD", PASSWORD),
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", rd.as_str()),
    ];
    let shell = [&[sdk][..], &vars].concat();

    let id = record(dir, &shell);
    let recorded = servers.each_ref().map(Counted::connections);
    assert!(recorded.iter().all(|&count| count > 0), "record passed a server by: {recorded:?}");

    replay(dir, &shell, &[&id]);
    // A clean shell: the names of the capture are enough.
    replay(dir, &[sdk], &[&id]);
    let fixed = [sdk, ("T_FIXED", "1")];
    let kept = reproit(dir, &fixed, &["keep", &id]);
    assert!(kept.status.success(), "{}", text(&kept));
    let checked = reproit(dir, &fixed, &["check", "--json"]);
    assert!(checked.status.success(), "{}", text(&checked));
    assert!(text(&checked).contains(r#""upstream_sockets":0"#), "{}", text(&checked));
    let exported = reproit(dir, &shell, &["export", &id, "--out", "bug.cap"]);
    assert!(exported.status.success(), "{}", text(&exported));
    replay(dir, &shell, &["bug.cap"]);

    // Every variable comes from `.env`, and the loader of the app puts it over the environment.
    let file = vars.map(|(name, value)| [name, "=", value, "\n"].concat()).concat();
    std::fs::write(dir.join(".env"), &file).unwrap();
    replay(dir, &[sdk], &[&id]);
    replay(dir, &[sdk], &["bug.cap"]);
    assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), file, ".env changed");

    let after = servers.each_ref().map(Counted::connections);
    assert_eq!(after, recorded, "a replay reached a real server");
}
