//! Isolation must not depend on an unchanged config, and a capture of an older CLI must replay as
//! before. Listeners stand for the real servers and must see no connection.
//!
//! `old_capture/c558ade.json` is a capture that `reproit proxy` of commit c558ade, which knew no
//! host and port variables, recorded from [`app`] with `CONFIG_LINE`, `REDIS_URL`,
//! `PLANE_DB`, `DB_HOST`, `DB_PORT`, `DB_CONNECTION=pgsql`, and a job queue in `REDIS_HOST` and
//! `REDIS_PORT`. The same binary replayed it as `still_fails` with one queue message.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;

use reproit_cli::project::Project;
use reproit_record::Capture;
use serde_json::{Value, json};

mod common;
use common::{edit_config, failed_capture, reproit, text};

const CONFIG_LINE: &str = "database = \"PLANE_DB\"";
const OLD: &str = include_str!("old_capture/c558ade.json");
/// The variables of the backends that [`app`] connects to when it starts, apart by `,`. Each one
/// is a URL variable, or `HOST_VARIABLE:PORT_VARIABLE`.
const BOOT_ENV: &str = "REPROIT_TEST_BOOT";
/// Set: the app reads its cache and adds a job in each request, as the recorded app did.
const JOBS_ENV: &str = "REPROIT_TEST_JOBS";

/// A variable as a dotenv loader gives it: `.env` does not override one that is set.
fn loaded(name: &str) -> String {
    let filed = || {
        let text = std::fs::read_to_string(".env").ok()?;
        let line = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('='));
        line.map(str::to_owned)
    };
    std::env::var(name).ok().or_else(filed).unwrap_or_else(|| panic!("{name} is not set"))
}

/// The `host:port` that the variables of `spec` give the app.
fn address(spec: &str) -> String {
    if let Some((host, port)) = spec.split_once(':') {
        return format!("{}:{}", loaded(host), loaded(port));
    }
    let url = loaded(spec);
    let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
    let rest = rest.rsplit('@').next().unwrap();
    rest.split(['/', '?']).next().unwrap().to_owned()
}

fn send(spec: &str, bytes: &str) -> String {
    let mut stream = TcpStream::connect(address(spec)).unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    stream.write_all(bytes.as_bytes()).unwrap();
    let mut reply = [0; 5];
    let len = stream.read(&mut reply).unwrap_or(0);
    String::from_utf8_lossy(&reply[..len]).into_owned()
}

#[test]
fn app() {
    let Ok(boot) = std::env::var(BOOT_ENV) else { return };
    for spec in boot.split(',').filter(|spec| !spec.is_empty()) {
        let address = address(spec);
        TcpStream::connect(&address).unwrap_or_else(|err| panic!("{spec} at {address}: {err}"));
    }
    let jobs = std::env::var(JOBS_ENV).is_ok();
    common::serve(16, |_| {
        let mut body = String::new();
        if jobs {
            body = send("REDIS_URL", "*2\r\n$3\r\nGET\r\n$8\r\ngreeting\r\n");
            send("REDIS_HOST:REDIS_PORT", "LPUSH celery a\r\nQUIT\r\n");
        }
        (500, Some(json!({"status": 500, "error": null})), body)
    });
}

/// A real server. It counts each connection that reaches it.
struct Live(TcpListener);

impl Live {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(listener)
    }

    fn port(&self) -> String {
        self.0.local_addr().unwrap().port().to_string()
    }

    fn url(&self, scheme: &str) -> String {
        format!("{scheme}://live:s3cret@127.0.0.1:{}/shop", self.port())
    }

    fn connections(&self) -> usize {
        let mut count = 0;
        loop {
            match self.0.accept() {
                Ok(_) => count += 1,
                Err(err) if err.kind() == ErrorKind::WouldBlock => return count,
                Err(err) => panic!("{err}"),
            }
        }
    }
}

/// A project whose app is [`app`], with `capture` in its store.
async fn project(dir: &Path, capture: &Capture) -> String {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", "app", "--nocapture", "--", "--port", "8000"];
    assert!(reproit(dir, &[], &args).status.success());
    Project::at(dir.to_path_buf()).unwrap().store.save(capture).await.unwrap();
    capture.id.to_string()
}

fn replay(dir: &Path, id: &str, env: &[(&str, &str)]) -> (Option<i32>, Value, String) {
    let out = reproit(dir, env, &[id, "--json"]);
    let said = text(&out);
    assert!(!said.contains("s3cret"), "a value was printed: {said}");
    let report = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code(), report, said)
}

/// The variables of the recorded app, pointed at listeners.
struct Recorded {
    servers: [Live; 4],
    vars: Vec<(&'static str, String)>,
}

impl Recorded {
    fn new() -> Self {
        let servers = [(); 4].map(|()| Live::new());
        let [cache, plane, db, queue] = &servers;
        let vars = vec![
            ("REDIS_URL", cache.url("redis")),
            ("PLANE_DB", plane.url("postgres")),
            ("DB_HOST", "127.0.0.1".into()),
            ("DB_PORT", db.port()),
            ("DB_CONNECTION", "pgsql".into()),
            ("REDIS_HOST", "127.0.0.1".into()),
            ("REDIS_PORT", queue.port()),
        ];
        Self { servers, vars }
    }

    fn shell(&self) -> Vec<(&str, &str)> {
        let mut env: Vec<_> = self.vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
        env.push((BOOT_ENV, "PLANE_DB,DB_HOST:DB_PORT"));
        env.push((JOBS_ENV, "1"));
        env
    }

    fn connections(&self) -> [usize; 4] {
        self.servers.each_ref().map(Live::connections)
    }
}

fn old() -> Capture {
    Capture::from_json(OLD.as_bytes()).unwrap()
}

fn assert_verdict((code, report, said): &(Option<i32>, Value, String)) {
    let queue = json!({"messages": 1, "variables": ["REDIS_HOST", "REDIS_PORT"]});
    assert_eq!(*code, Some(1), "{said}");
    let got = (&report["result"], &report["upstream_sockets"], &report["queue"]);
    assert_eq!(got, (&json!("still_fails"), &json!(0), &queue), "{said}");
}

/// The app needs `DB_HOST` to start, which the old CLI did not record, and its job queue in
/// `REDIS_HOST` goes to the stand-in although the capture calls Redis.
#[tokio::test]
async fn a_capture_of_c558ade_replays_as_it_did() {
    let tmp = tempfile::tempdir().unwrap();
    let id = project(tmp.path(), &old()).await;
    edit_config(tmp.path(), "database = \"DATABASE_URL\"", CONFIG_LINE);
    let recorded = Recorded::new();
    assert_verdict(&replay(tmp.path(), &id, &recorded.shell()));
    assert_eq!(recorded.connections(), [0; 4]);
}

/// The `[env]` line is gone, and the capture still names `PLANE_DB`.
#[tokio::test]
async fn a_url_variable_that_env_no_longer_names_stays_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let id = project(tmp.path(), &old()).await;
    let recorded = Recorded::new();
    assert_verdict(&replay(tmp.path(), &id, &recorded.shell()));
    assert_eq!(recorded.connections(), [0; 4], "from the shell");

    // Only `.env` has it, so removal would let the loader of the app take it from there.
    std::fs::write(tmp.path().join(".env"), format!("PLANE_DB={}\n", recorded.vars[1].1)).unwrap();
    let mut shell = recorded.shell();
    shell.retain(|(name, _)| *name != "PLANE_DB");
    assert_verdict(&replay(tmp.path(), &id, &shell));
    assert_eq!(recorded.connections(), [0; 4], "from .env");
}

/// A capture as this CLI records it, with `backend` in `backend_env`.
fn capture(backend: &[(&str, &str)]) -> Capture {
    let mut capture = failed_capture(1_797_166_490_000, None);
    let marked = backend.iter().copied().chain([("reproit:pairs", "")]);
    let owned = marked.map(|(k, v)| (k.to_owned(), v.to_owned()));
    capture.backend_env = Some(owned.collect::<BTreeMap<_, _>>());
    capture
}

/// The `[env]` pair is gone. The capture names both variables, so replay needs no config.
#[tokio::test]
async fn a_pair_that_env_no_longer_names_stays_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let shape = [("APP_HOST", "pair+postgres:///APP_PG_PORT")];
    let id = project(tmp.path(), &capture(&shape)).await;
    let live = Live::new();
    let port = live.port();
    let boot = (BOOT_ENV, "APP_HOST:APP_PG_PORT");
    let shell = [boot, ("APP_HOST", "127.0.0.1"), ("APP_PG_PORT", &port)];
    let (code, report, said) = replay(tmp.path(), &id, &shell);
    assert_eq!((code, &report["result"]), (Some(1), &json!("still_fails")), "{said}");
    assert_eq!(live.connections(), 0, "from the shell");

    let file = format!("APP_HOST=127.0.0.1\nAPP_PG_PORT={port}\n");
    std::fs::write(tmp.path().join(".env"), file).unwrap();
    let (code, _, said) = replay(tmp.path(), &id, &[boot]);
    assert_eq!(code, Some(1), "{said}");
    assert_eq!(live.connections(), 0, "from .env");
}

/// A Kafka value has no scheme, so replay cannot tell which proxy takes the variable.
#[tokio::test]
async fn a_variable_of_no_known_backend_stops_the_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let id = project(tmp.path(), &capture(&[("ORDERS_BOOT", "")])).await;
    let live = Live::new();
    let broker = format!("127.0.0.1:{}", live.port());
    let shell = [(BOOT_ENV, "ORDERS_BOOT"), ("ORDERS_BOOT", broker.as_str())];
    let from_file = [(BOOT_ENV, "ORDERS_BOOT")];
    for (file, env) in
        [(String::new(), &shell[..]), (format!("ORDERS_BOOT={broker}\n"), &from_file)]
    {
        std::fs::write(tmp.path().join(".env"), file).unwrap();
        let (code, report, said) = replay(tmp.path(), &id, env);
        assert_eq!((code, &report["result"]), (Some(2), &json!("error")), "{said}");
        assert!(said.contains("[env] kafka = \"ORDERS_BOOT\""), "{said}");
        assert!(!said.contains(&broker), "{said}");
        assert_eq!(live.connections(), 0);
    }
    // With no value here, nothing can reach a server, so the app runs.
    std::fs::remove_file(tmp.path().join(".env")).unwrap();
    let (code, _, said) = replay(tmp.path(), &id, &[(BOOT_ENV, "")]);
    assert_eq!(code, Some(1), "{said}");
}
