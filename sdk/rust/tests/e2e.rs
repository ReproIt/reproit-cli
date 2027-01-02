//! Golden flow: real `reproit`, Postgres and Redis, and a buggy then fixed axum app.
// The flow starts its services with a bash script and links the app with symlinks, so only Unix
// runs it.
#![cfg(unix)]

mod pool;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use std::{fs, thread};

use reproit_engine::Cipher;
use reproit_record::{Call, Capture};
use serde_json::Value;

const MOCK_BODY: &str =
    "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"rate\": 1.5}";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn build(args: &[&str], fixed: bool) {
    let mut cmd = Command::new(env!("CARGO"));
    cmd.arg("build").args(args).current_dir(root()).env_remove("REPROIT_E2E_FIXED");
    cmd.envs(fixed.then_some(("REPROIT_E2E_FIXED", "1")));
    if args.contains(&"reproit-cli") {
        cmd.env_remove("CARGO_TARGET_DIR");
    }
    assert!(cmd.status().unwrap().success(), "cargo build {args:?} failed");
}

/// The `reproit` binary and the buggy and fixed app. Built once, because the tests run in
/// parallel and both app builds write the same example file.
struct Built {
    bin: PathBuf,
    buggy: PathBuf,
    fixed: PathBuf,
}

fn built() -> &'static Built {
    static BUILT: OnceLock<Built> = OnceLock::new();
    BUILT.get_or_init(|| {
        let bin = std::env::var("REPROIT_BIN").map_or_else(
            |_| {
                build(&["-p", "reproit-cli"], false);
                root().join("target/debug/reproit")
            },
            PathBuf::from,
        );
        assert!(bin.exists(), "reproit binary missing at {}: set REPROIT_BIN", bin.display());
        let target = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".into());
        let dir = root().join(target).join("debug/examples");
        let app = |fixed: bool, name: &str| {
            build(&["-p", "reproit", "--example", "e2e_app"], fixed);
            // A copy over an old build rewrites its inode, and macOS then kills the binary at
            // exec (its cached code signature no longer matches). A new file gets a new inode.
            let _ = fs::remove_file(dir.join(name));
            fs::copy(dir.join("e2e_app"), dir.join(name)).unwrap();
            dir.join(name)
        };
        Built { buggy: app(false, "e2e_app-buggy"), fixed: app(true, "e2e_app-fixed"), bin }
    })
}

/// Points `app` at a built app with a symlink. A copy would open `app` for writing, and a
/// process that another test thread forks in that moment inherits the write handle until it
/// execs: starting `app` then fails with "Text file busy" (ETXTBSY) on Linux.
fn use_app(built: &Path, app: &Path) {
    match fs::remove_file(app) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => panic!("cannot replace {}: {err}", app.display()),
    }
    std::os::unix::fs::symlink(built, app).unwrap();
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

fn services_script() -> PathBuf {
    root().join("scripts/e2e-services.sh")
}

/// The script's stop is safe to repeat, and a no-op when nothing started.
fn stop_services(svc: &Path) {
    Command::new(services_script()).arg("stop").arg(svc).status().unwrap();
}

/// The sealed capture `id` of the project at `proj`, opened with its local key.
fn open_capture(proj: &Path, id: &str) -> Capture {
    let key = fs::read_to_string(proj.join(".reproit/local.key")).unwrap();
    let sealed = fs::read(proj.join(format!(".reproit/captures/{id}.cap"))).unwrap();
    Capture::from_json(&Cipher::from_hex(key.trim()).unwrap().open(&sealed).unwrap()).unwrap()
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

/// The flow calls the mock twice (orders 7 and 8), so its listener closes itself after two.
fn start_mock() -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let thread = thread::spawn(move || {
        for sock in listener.incoming().take(2) {
            let mut sock = sock.unwrap();
            let _ = sock.read(&mut [0; 4096]);
            let _ = sock.write_all(MOCK_BODY.as_bytes());
        }
    });
    (url, thread)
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
    let out = Command::new(services_script()).arg("start").arg(svc).output().unwrap();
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

/// One test's services and project. `Rig` stops what it started, also on a failed assertion.
struct Flow {
    tmp: PathBuf,
    rig: Rig,
    db_url: String,
    redis_url: String,
    proj: PathBuf,
    app: PathBuf,
    built: &'static Built,
}

impl Flow {
    /// Starts the services, seeds them, and makes a project with the buggy app.
    fn new(tag: &str) -> Option<Self> {
        let tmp = std::env::temp_dir().join(format!("reproit-rust-{tag}-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let rig = Rig { svc: tmp.join("svc"), proxy: None };
        let (db_url, redis_url) = start_services(&rig.svc)?;
        let built = built();
        let seed = "CREATE TABLE orders (id int primary key, item text not null, price_cents int); \
                    INSERT INTO orders VALUES (7, 'lamp', NULL), (8, 'desk', 4900)";
        sh("psql", &[&db_url, "-q", "-c", seed]);
        sh("redis-cli", &["-u", &redis_url, "SET", "discount:7", "10"]);
        let proj = tmp.join("proj");
        let (app, config) = (proj.join("app"), proj.join(".reproit/config.toml"));
        fs::create_dir_all(&proj).unwrap();
        use_app(&built.buggy, &app);
        let flow = Self { tmp, rig, db_url, redis_url, proj, app, built };
        assert!(flow.run("", &["init", "--", flow.app.to_str().unwrap()]).status.success());
        // Port 0 for every proxy address, so runs never collide on the default ports.
        let ports = (0..4).fold(fs::read_to_string(&config).unwrap(), |text, n| {
            text.replace(&format!("\"127.0.0.1:741{n}\""), "\"127.0.0.1:0\"")
        });
        fs::write(&config, ports).unwrap();
        Some(flow)
    }

    fn run(&self, mock_url: &str, args: &[&str]) -> Output {
        reproit(&self.built.bin, &self.proj, mock_url, args)
    }

    /// Starts `reproit proxy -- app` and returns the app port once the app listens.
    fn record(&mut self, mock_url: &str) -> u16 {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut proxy = Command::new(&self.built.bin);
        proxy.args(["proxy", "--", self.app.to_str().unwrap()]).current_dir(&self.proj);
        proxy.env("DATABASE_URL", &self.db_url).env("REDIS_URL", &self.redis_url);
        proxy.env("MOCK_URL", mock_url).env("PORT", port.to_string());
        let log = fs::File::create(self.tmp.join("proxy.log")).unwrap();
        self.rig.proxy = Some(proxy.stdout(Stdio::null()).stderr(log).spawn().unwrap());
        wait_for("the app port", || TcpStream::connect(("127.0.0.1", port)).is_ok());
        port
    }

    /// Waits until reproit proxy exits, then stops the services so replay cannot reach them.
    fn end_record(&mut self) {
        let mut proxy = self.rig.proxy.take().unwrap();
        wait_for("reproit proxy to exit", || proxy.try_wait().unwrap().is_some());
        stop_services(&self.rig.svc);
    }
}

#[test]
fn golden_flow_record_replay_fix_keep_check() {
    let (url, mock) = start_mock();
    let Some(mut flow) = Flow::new("e2e") else { return };
    let port = flow.record(&url);
    assert_eq!(get_status(port, "/orders/7"), Some(500));
    assert_eq!(get_status(port, "/orders/8"), Some(200));
    sh("kill", &["-TERM", &flow.rig.proxy.as_ref().unwrap().id().to_string()]);
    flow.end_record();
    mock.join().unwrap();
    let run = |args: &[&str]| flow.run(&url, args);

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

    use_app(&flow.built.fixed, &flow.app);
    assert_eq!(json_of(&run(&[&id, "--json"]))["result"], "fixed");
    assert!(run(&["keep", &id]).status.success());
    let check = run(&["check"]);
    assert!(check.status.success() && String::from_utf8_lossy(&check.stdout).contains("PASS"));

    use_app(&flow.built.buggy, &flow.app);
    let check = run(&["check"]);
    assert!(
        check.status.code() == Some(1)
            && String::from_utf8_lossy(&check.stdout).contains("REGRESSION")
    );
    fs::remove_dir_all(&flow.tmp).unwrap();
}

/// Drivers write transaction statements without a tag. Concurrent transactions must keep every
/// capture, and each capture must replay in a fresh process, whose connections are all new.
#[test]
fn concurrent_transactions_keep_every_capture_and_replay() {
    const KINDS: [&str; 7] = ["commit", "drop", "abort", "tokio", "held", "ok", "hang"];
    let Some(mut flow) = Flow::new("tx") else { return };
    sh("psql", &[&flow.db_url, "-q", "-c", "CREATE TABLE marks (id int)"]);
    let config = flow.proj.join(".reproit/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{text}\n[record]\ncooldown_secs = 0\n")).unwrap();
    let port = flow.record("-");
    thread::scope(|scope| {
        for (worker, kind) in KINDS.iter().cycle().take(14).enumerate() {
            scope.spawn(move || {
                for id in (0..5).map(|round| 100 * worker + round) {
                    let path = format!("/tx/{kind}/{id}");
                    if *kind == "hang" {
                        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
                        write!(sock, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                        thread::sleep(Duration::from_millis(60));
                        continue; // The client disconnects during the query.
                    }
                    let want = if *kind == "ok" { 200 } else { 500 };
                    assert_eq!(get_status(port, &path), Some(want), "{path}");
                }
            });
        }
    });
    sh("kill", &["-TERM", &flow.rig.proxy.as_ref().unwrap().id().to_string()]);
    flow.end_record();
    let log = fs::read_to_string(flow.tmp.join("proxy.log")).unwrap();
    let stats = log.lines().find(|l| l.starts_with('{') && l.contains("\"record\"")).unwrap();
    let stats: Value = serde_json::from_str(stats).unwrap();
    let got = (&stats["record"]["captures"], &stats["record"]["dropped_ambiguous"]);
    assert_eq!(got, (&50.into(), &0.into()), "{stats}");

    let bugs = json_of(&flow.run("-", &["bugs", "--json"]));
    let bugs = bugs["bugs"].as_array().unwrap();
    assert_eq!(bugs.len(), 50);
    for bug in bugs {
        let replay = json_of(&flow.run("-", &[bug["id"].as_str().unwrap(), "--json"]));
        let want = (&"still_fails".into(), &0.into());
        assert_eq!((&replay["result"], &replay["upstream_sockets"]), want, "{bug} {replay}");
    }
    fs::remove_dir_all(&flow.tmp).unwrap();
}

/// Waits for the pid file of the buggy crash route, then SIGKILLs that app process.
fn kill_on_pid_file(file: &Path) {
    wait_for("crash.pid", || fs::read_to_string(file).is_ok_and(|t| !t.is_empty()));
    sh("kill", &["-KILL", fs::read_to_string(file).unwrap().trim()]);
}

#[test]
fn crash_record_replay_fix_keep_check() {
    let Some(mut flow) = Flow::new("crash") else { return };
    let config = flow.proj.join(".reproit/config.toml");
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace("request_timeout_ms = 30000", "request_timeout_ms = 2000");
    fs::write(&config, text).unwrap();
    // Record: the app does its Postgres query, hangs, and is killed with the request open.
    let (port, pid_file) = (flow.record("-"), flow.proj.join("crash.pid"));
    let request = thread::spawn(move || get_status(port, "/crash/8"));
    kill_on_pid_file(&pid_file);
    assert_eq!(request.join().unwrap(), None);
    flow.end_record();
    let run = |args: &[&str]| flow.run("-", args);

    let bugs = json_of(&run(&["bugs", "--json"]));
    let bug = &bugs["bugs"][0];
    assert_eq!(bugs["bugs"].as_array().map(Vec::len), Some(1), "bugs: {bugs}");
    assert_eq!(
        (&bug["capture_status"], &bug["error"]["kind"]),
        (&"process_crashed".into(), &"process_crashed".into())
    );
    let id = bug["id"].as_str().unwrap().to_owned();
    let capture = open_capture(&flow.proj, &id);
    assert!(
        matches!(&capture.effects[..], [e] if matches!(&e.call, Call::Postgres { steps } if steps[0].sql.contains("SELECT item"))),
        "{capture:?}"
    );

    // Replay: the buggy app hangs past the request timeout, then it is killed. Both still fail.
    let replay = json_of(&run(&[&id, "--json"]));
    let want = (&"still_fails".into(), &0.into(), &"no_response".into());
    assert_eq!((&replay["result"], &replay["upstream_sockets"], &replay["error"]["kind"]), want);
    fs::remove_file(&pid_file).unwrap();
    let mut replay = Command::new(&flow.built.bin);
    replay.args([id.as_str(), "--json"]).current_dir(&flow.proj).env("MOCK_URL", "-");
    let replay = replay.env_remove("DATABASE_URL").stdout(Stdio::piped()).spawn().unwrap();
    kill_on_pid_file(&pid_file);
    let replay = json_of(&replay.wait_with_output().unwrap());
    assert_eq!(
        (&replay["result"], &replay["error"]["kind"]),
        (&"still_fails".into(), &"app_exited".into())
    );
    assert!(replay["error"]["message"].as_str().unwrap().contains("SIGKILL"), "{replay}");

    use_app(&flow.built.fixed, &flow.app);
    assert_eq!(json_of(&run(&[&id, "--json"]))["result"], "fixed");
    assert!(run(&["keep", &id]).status.success());
    let check = run(&["check"]);
    let out = String::from_utf8_lossy(&check.stdout);
    assert!(out.contains("PASS"), "{out}{}", String::from_utf8_lossy(&check.stderr));
    fs::remove_dir_all(&flow.tmp).unwrap();
}

/// `reproit mcp` with one `tools/call`, and the tool's JSON result.
fn mcp_call(bin: &Path, dir: &Path, name: &str, arguments: &Value) -> Value {
    let mut mcp = Command::new(bin);
    mcp.arg("mcp").current_dir(dir).env("MOCK_URL", "http://127.0.0.1:9");
    let mut child = mcp.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let call = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}});
    writeln!(child.stdin.take().unwrap(), "{call}").unwrap();
    let reply: Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// An authored capture with no recording and no services: `create` names each call the spec
/// does not answer, refuses a spec that does not fail, and seals one that does. The sealed
/// capture then replays, is fixed, kept, and checked like a recorded one.
#[test]
fn authored_create_verifies_then_seals() {
    let built = built();
    let tmp = std::env::temp_dir().join(format!("reproit-rust-authored-{}", std::process::id()));
    let (proj, app) = (tmp.join("proj"), tmp.join("proj/app"));
    fs::create_dir_all(&proj).unwrap();
    use_app(&built.buggy, &app);
    let run = |args: &[&str]| reproit(&built.bin, &proj, "http://127.0.0.1:9", args);
    assert!(run(&["init", "--", app.to_str().unwrap()]).status.success());
    let mut spec = serde_json::json!({"request": {"method": "GET", "path": "/discount/7"},
        "clock": 1_765_800_000_000_u64, "calls": {}});
    let first = mcp_call(&built.bin, &proj, "create", &serde_json::json!({"spec": spec}));
    assert_eq!(first["result"], "diverged", "{first}");
    let create = |spec: &Value| {
        fs::write(proj.join("spec.json"), spec.to_string()).unwrap();
        run(&["create", "spec.json", "--json"])
    };
    let created = loop {
        let out = create(&spec);
        let reply = json_of(&out);
        if reply["result"] == "created" {
            break reply;
        }
        assert_eq!((&reply["result"], out.status.code()), (&"diverged".into(), Some(3)), "{reply}");
        let key = reply["call_key"].as_str().unwrap().to_owned();
        assert!(reply["snippet"][&key].is_object() || key.starts_with("redis:"), "{reply}");
        assert!(spec["calls"].get(&key).is_none(), "{key} diverged twice");
        let answer = if key.starts_with("redis:get:") {
            Value::Null
        } else {
            serde_json::json!({"status": 200, "body": {"rate": 1.5}})
        };
        spec["calls"][key] = answer;
    };
    assert_eq!(spec["calls"].as_object().map(serde_json::Map::len), Some(2), "{spec}");

    // The same spec with a discount does not fail, so it is refused and nothing is sealed.
    let mut passing = spec.clone();
    let redis_key = passing["calls"]
        .as_object()
        .unwrap()
        .keys()
        .find(|k| k.starts_with("redis:"))
        .unwrap()
        .clone();
    passing["calls"][redis_key] = "10".into();
    let refused = create(&passing);
    assert_eq!(refused.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("error: authored capsule did not reproduce a failure"), "{stderr}");

    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (&created["origin"], &created["replay"]["upstream_sockets"]),
        (&"authored".into(), &0.into())
    );
    assert_eq!(json_of(&run(&["list", "--json"]))["bugs"].as_array().map(Vec::len), Some(1));
    let capture = open_capture(&proj, &id);
    assert_eq!((capture.origin, capture.answers.len()), (reproit_record::Origin::Authored, 2));
    let replay = json_of(&run(&[&id, "--json"]));
    let want = (&"still_fails".into(), &0.into(), &"panic".into());
    assert_eq!((&replay["result"], &replay["upstream_sockets"], &replay["error"]["kind"]), want);
    use_app(&built.fixed, &app);
    assert_eq!(json_of(&run(&[&id, "--json"]))["result"], "fixed");
    assert!(run(&["keep", &id]).status.success());
    assert!(String::from_utf8_lossy(&run(&["check"]).stdout).contains("PASS (1 checks)"));

    // The same request is a happy path on the fixed app: a success check, and the bug brings it
    // back as a regression. On the buggy app a success check of it is refused.
    fs::write(proj.join("spec.json"), spec.to_string()).unwrap();
    let success = json_of(&run(&["create", "spec.json", "--success", "--name", "happy", "--json"]));
    let sid = success["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (&success["kind"], &success["replay"]["result"]),
        (&"success".into(), &"pass".into())
    );
    let successes = json_of(&run(&["list", "--success", "--json"]));
    assert_eq!(successes["bugs"].as_array().map(Vec::len), Some(1), "{successes}");
    assert!(run(&["keep", &sid]).status.success());
    let check = String::from_utf8_lossy(&run(&["check"]).stdout).into_owned();
    assert!(check.contains(&format!("PASS [success] happy ({sid})")), "{check}");
    assert!(check.contains(&format!("PASS [bug] {id}")), "{check}");
    use_app(&built.buggy, &app);
    let check = run(&["check"]);
    let text = String::from_utf8_lossy(&check.stdout);
    assert_eq!(check.status.code(), Some(1), "{text}");
    assert!(text.contains(&format!("REGRESSION [success] happy ({sid})")), "{text}");
    assert_eq!(json_of(&run(&[&sid, "--json"]))["result"], "regression");
    let refused = run(&["create", "spec.json", "--success"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("success capsule did not pass"));
    assert!(run(&["remove", &id]).status.success());
    fs::remove_dir_all(&tmp).unwrap();
}
