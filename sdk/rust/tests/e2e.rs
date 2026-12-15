//! Golden flow: real `reproit`, Postgres and Redis, and a buggy then fixed axum app.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;
use std::{fs, thread};

use serde_json::Value;

const MOCK_BODY: &str =
    "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"rate\": 1.5}";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn build(args: &[&str], fixed: bool) {
    let mut cmd = Command::new(env!("CARGO"));
    cmd.arg("build").args(args).current_dir(root()).env_remove("REPROIT_E2E_FIXED");
    if fixed {
        cmd.env("REPROIT_E2E_FIXED", "1");
    }
    if args.contains(&"reproit-cli") {
        cmd.env_remove("CARGO_TARGET_DIR");
    }
    assert!(cmd.status().unwrap().success(), "cargo build {args:?} failed");
}

fn build_app(fixed: bool, to: &Path) {
    build(&["-p", "reproit", "--example", "e2e_app"], fixed);
    let dir = root().join(std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".into()));
    fs::copy(dir.join("debug/examples/e2e_app"), to).unwrap();
}

fn get_status(port: u16, path: &str) -> Option<u16> {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).ok()?;
    write!(sock, "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").ok()?;
    let mut text = String::new();
    sock.read_to_string(&mut text).ok()?;
    text.split(' ').nth(1)?.parse().ok()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..1200 {
        if done() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

/// The script's stop is safe to repeat, and a no-op when nothing started.
fn stop_services(svc: &Path) {
    let script = root().join("scripts/e2e-services.sh");
    Command::new(script).arg("stop").arg(svc).status().unwrap();
}

/// Everything the flow starts, stopped even when an assertion fails.
struct Rig {
    svc: PathBuf,
    proxy: Option<Child>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut proxy) = self.proxy.take() {
            let _ = proxy.kill();
            let _ = proxy.wait();
        }
        stop_services(&self.svc);
    }
}

struct Mock {
    url: String,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Mock {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            while !flag.load(SeqCst) {
                let Ok((mut sock, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                sock.set_nonblocking(false).unwrap();
                let _ = sock.read(&mut [0; 4096]);
                let _ = sock.write_all(MOCK_BODY.as_bytes());
            }
        });
        Self { url, stop, thread: Some(thread) }
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn sh(program: &str, args: &[&str]) {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(out.status.success(), "{program}: {}", String::from_utf8_lossy(&out.stderr));
}

/// Starts throwaway Postgres and Redis, or returns `None` and says why the test is skipped.
fn start_services(svc: &Path) -> Option<(String, String)> {
    for bin in ["initdb", "pg_ctl", "psql", "redis-server", "redis-cli"] {
        if !Command::new("which").arg(bin).output().unwrap().status.success() {
            println!("SKIP e2e: {bin} is not installed");
            return None;
        }
    }
    let script = root().join("scripts/e2e-services.sh");
    let out = Command::new(script).arg("start").arg(svc).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    let find = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)).unwrap().to_owned();
    Some((find("DATABASE_URL="), find("REDIS_URL=")))
}

/// Runs the CLI with the upstream URLs removed, so a replay that reached for them would fail.
fn reproit(bin: &Path, dir: &Path, mock_url: &str, args: &[&str]) -> Output {
    let mut cmd = Command::new(bin);
    // The recorded call to the mock has this URL, so replay must build the same one.
    cmd.args(args).current_dir(dir).env("MOCK_URL", mock_url);
    cmd.env_remove("DATABASE_URL").env_remove("REDIS_URL").output().unwrap()
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

#[test]
fn golden_flow_record_replay_fix_keep_check() {
    let tmp = std::env::temp_dir().join(format!("reproit-rust-e2e-{}", std::process::id()));
    fs::create_dir_all(&tmp).unwrap();
    let mock = Mock::start();
    let url = mock.url.clone();
    let mut rig = Rig { svc: tmp.join("svc"), proxy: None };
    let Some((db_url, redis_url)) = start_services(&rig.svc) else { return };
    let bin = std::env::var("REPROIT_BIN").map_or_else(
        |_| {
            build(&["-p", "reproit-cli"], false);
            root().join("target/debug/reproit")
        },
        PathBuf::from,
    );
    assert!(bin.exists(), "reproit binary missing at {}: set REPROIT_BIN", bin.display());
    let (buggy, fixed) = (tmp.join("app-buggy"), tmp.join("app-fixed"));
    build_app(false, &buggy);
    build_app(true, &fixed);

    let seed = "CREATE TABLE orders (id int primary key, item text not null, price_cents int); \
                INSERT INTO orders VALUES (7, 'lamp', NULL), (8, 'desk', 4900)";
    sh("psql", &[&db_url, "-q", "-c", seed]);
    sh("redis-cli", &["-u", &redis_url, "SET", "discount:7", "10"]);

    let proj = tmp.join("proj");
    let (app, config) = (proj.join("app"), proj.join(".reproit/config.toml"));
    fs::create_dir_all(&proj).unwrap();
    fs::copy(&buggy, &app).unwrap();
    let run = |args: &[&str]| reproit(&bin, &proj, &url, args);
    let app_arg = app.to_str().unwrap();
    assert!(run(&["init", "--", app_arg]).status.success());
    // Port 0 for every proxy address, so runs never collide on the default ports.
    let ports = (0..4).fold(fs::read_to_string(&config).unwrap(), |text, n| {
        text.replace(&format!("\"127.0.0.1:741{n}\""), "\"127.0.0.1:0\"")
    });
    fs::write(&config, ports).unwrap();

    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut proxy = Command::new(&bin);
    proxy.args(["proxy", "--", app_arg]).current_dir(&proj);
    proxy.env("DATABASE_URL", &db_url).env("REDIS_URL", &redis_url).env("MOCK_URL", &url);
    proxy.env("PORT", port.to_string()).stdout(Stdio::null()).stderr(Stdio::null());
    rig.proxy = Some(proxy.spawn().unwrap());
    wait_for("the app port", || TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert_eq!(get_status(port, "/orders/7"), Some(500));
    assert_eq!(get_status(port, "/orders/8"), Some(200));

    let mut proxy = rig.proxy.take().unwrap();
    sh("kill", &["-TERM", &proxy.id().to_string()]);
    wait_for("reproit proxy to exit", || proxy.try_wait().unwrap().is_some());
    stop_services(&rig.svc);
    drop(mock);

    let bugs = json_of(&run(&["bugs", "--json"]));
    assert_eq!(bugs["bugs"].as_array().map(Vec::len), Some(1), "bugs: {bugs}");
    let id = bugs["bugs"][0]["id"].as_str().unwrap().to_owned();
    let replay = json_of(&run(&[&id, "--json"]));
    assert_eq!(
        (&replay["result"], &replay["upstream_sockets"]),
        (&"still_fails".into(), &0.into())
    );
    assert_eq!(replay["error"]["kind"], "panic", "{replay}");
    assert!(replay["error"]["message"].as_str().unwrap().contains("price_cents is NULL"));

    fs::copy(&fixed, &app).unwrap();
    assert_eq!(json_of(&run(&[&id, "--json"]))["result"], "fixed");
    assert!(run(&["keep", &id]).status.success());
    let check = run(&["check"]);
    assert!(check.status.success() && String::from_utf8_lossy(&check.stdout).contains("PASS"));

    fs::copy(&buggy, &app).unwrap();
    let check = run(&["check"]);
    assert!(
        check.status.code() == Some(1)
            && String::from_utf8_lossy(&check.stdout).contains("REGRESSION")
    );
    fs::remove_dir_all(&tmp).unwrap();
}
