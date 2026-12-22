//! Job golden flow: real `reproit`, Postgres and Redis, and a buggy then fixed queue worker.
// The flow starts its services with a bash script, so only Unix runs it.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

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

fn reproit_bin() -> PathBuf {
    let bin = std::env::var("REPROIT_BIN").map_or_else(
        |_| {
            build(&["-p", "reproit-cli"], false);
            root().join("target/debug/reproit")
        },
        PathBuf::from,
    );
    assert!(bin.exists(), "reproit binary missing at {}: set REPROIT_BIN", bin.display());
    bin
}

/// Builds the worker and copies it to `dest`.
fn build_app(fixed: bool, dest: &Path) {
    build(&["-p", "reproit", "--example", "jobs_app"], fixed);
    let target = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".into());
    fs::copy(root().join(target).join("debug/examples/jobs_app"), dest).unwrap();
}

fn sh(program: &str, args: &[&str]) {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(out.status.success(), "{program}: {}", String::from_utf8_lossy(&out.stderr));
}

/// Throwaway Postgres and Redis, stopped also when an assertion fails.
struct Services {
    dir: PathBuf,
    db_url: String,
    redis_url: String,
}

impl Services {
    fn script(command: &str, dir: &Path) -> Output {
        let script = root().join("scripts/e2e-services.sh");
        Command::new(script).arg(command).arg(dir).output().unwrap()
    }

    /// `None`, after it says why, when a server is not installed.
    fn start(dir: PathBuf) -> Option<Self> {
        for bin in ["initdb", "pg_ctl", "psql", "redis-server", "redis-cli"] {
            if !Command::new("which").arg(bin).output().unwrap().status.success() {
                println!("SKIP e2e jobs: {bin} is not installed");
                return None;
            }
        }
        let mut services = Self { dir, db_url: String::new(), redis_url: String::new() };
        let out = Self::script("start", &services.dir);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        let find = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)).unwrap().to_owned();
        (services.db_url, services.redis_url) = (find("DATABASE_URL="), find("REDIS_URL="));
        Some(services)
    }
}

impl Drop for Services {
    fn drop(&mut self) {
        Self::script("stop", &self.dir);
    }
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

#[test]
fn job_flow_record_replay_fix_keep_check() {
    let tmp = std::env::temp_dir().join(format!("reproit-rust-jobs-{}", std::process::id()));
    let proj = tmp.join("proj");
    fs::create_dir_all(&proj).unwrap();
    let Some(services) = Services::start(tmp.join("svc")) else { return };
    let (bin, buggy, fixed) = (reproit_bin(), tmp.join("buggy"), tmp.join("fixed"));
    build_app(false, &buggy);
    build_app(true, &fixed);
    let seed = "CREATE TABLE orders (id int primary key, price_cents int); \
                INSERT INTO orders VALUES (7, NULL), (8, 4900)";
    sh("psql", &[&services.db_url, "-q", "-c", seed]);
    let messages =
        [r#"{"id":"m-8","payload":{"order":8}}"#, r#"{"id":"m-7","payload":{"order":7}}"#];
    let mut push = vec!["-u", &services.redis_url, "RPUSH", "jobs"];
    push.extend(messages);
    sh("redis-cli", &push);
    sh("redis-cli", &["-u", &services.redis_url, "SET", "discount:7", "10"]);

    let app = proj.join("app");
    fs::copy(&buggy, &app).unwrap();
    // The replay gets no server URL, so a replay that reached for one would fail.
    let run = |args: &[&str]| {
        let mut cmd = Command::new(&bin);
        cmd.args(args).current_dir(&proj);
        for name in ["DATABASE_URL", "REDIS_URL", "QUEUE_URL"] {
            cmd.env_remove(name);
        }
        cmd.output().unwrap()
    };
    assert!(run(&["init", "--", app.to_str().unwrap()]).status.success());
    // Port 0 for every proxy address, so runs never collide on the default ports.
    let config = proj.join(".reproit/config.toml");
    let ports = (0..4).fold(fs::read_to_string(&config).unwrap(), |text, n| {
        text.replace(&format!("\"127.0.0.1:741{n}\""), "\"127.0.0.1:0\"")
    });
    fs::write(&config, ports).unwrap();

    // The worker exits when the queue is empty, and the proxy exits with it. `QUEUE_URL` is not
    // a variable that the proxy rewrites, so the consumer is not recorded.
    let mut record = Command::new(&bin);
    record.args(["proxy", "--", app.to_str().unwrap()]).current_dir(&proj);
    record.env("DATABASE_URL", &services.db_url).env("REDIS_URL", &services.redis_url);
    let out = record.env("QUEUE_URL", &services.redis_url).output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(String::from_utf8_lossy(&out.stdout).contains("charged 4900"), "{log}");
    drop(services);

    let bugs = json_of(&run(&["bugs", "--json"]));
    assert_eq!(bugs["bugs"].as_array().map(Vec::len), Some(1), "bugs: {bugs}\n{log}");
    let id = bugs["bugs"][0]["id"].as_str().unwrap().to_owned();
    let replay = json_of(&run(&[&id, "--json"]));
    assert_eq!(
        (&replay["result"], &replay["upstream_sockets"]),
        (&"still_fails".into(), &0.into()),
        "{replay}"
    );
    // The message ID is metadata, so the replay passed it to the handler.
    assert_eq!(replay["error"]["message"], "message m-7: price_cents is NULL", "{replay}");

    let use_app = |built: &Path| {
        // A new file gets a new inode, so macOS does not use the signature of the old binary.
        fs::remove_file(&app).unwrap();
        fs::copy(built, &app).unwrap();
    };
    use_app(&fixed);
    let replay = json_of(&run(&[&id, "--json"]));
    assert_eq!((&replay["result"], &replay["upstream_sockets"]), (&"fixed".into(), &0.into()));
    assert!(run(&["keep", &id]).status.success());
    let check = run(&["check"]);
    assert!(check.status.success() && String::from_utf8_lossy(&check.stdout).contains("PASS"));

    use_app(&buggy);
    let check = run(&["check"]);
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(check.status.code() == Some(1) && text.contains("REGRESSION"), "{text}");
    fs::remove_dir_all(&tmp).unwrap();
}
