//! Trial 30 (decision 291): a route allocates until a 256 MiB cgroup limit
//! gives a `memory_pressure` capture. Replay gives the app the recorded
//! limit, so the unchanged app gives `still_fails` within the replay bound
//! on a host with no limit. A fix that stops at a bound and answers 503
//! gives `different_failure`, `keep --expect-failure` keeps it, and `check`
//! passes until the fix is reverted.
//!
//! The test binary is also the app: `app` is an ignored test that runs only
//! when `REPROIT_MODE` is set. The CLI binary must be built
//! (`cargo build -p reproit-cli`).

use std::fs::File;
use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use reproit_record::decode_capture;

mod common;

static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

const LIMIT_BYTES: u64 = 256 << 20;
const CHUNK_BYTES: usize = 16 << 20;
const BOUND_CHUNKS: usize = 4;
/// A replay with no limit stops here and waits, so it holds at most this.
const CAP_BYTES: u64 = 1 << 30;
/// The CLI ends a target after 60 s. A replay that reaches the limit ends
/// well before.
const REPLAY_BOUND: Duration = Duration::from_secs(60);
const DEADLINE: Duration = Duration::from_secs(30);
const COMMAND_TIME: Duration = Duration::from_secs(300);

/// Allocates in one call and never answers. In record mode it reports its
/// memory in the cgroup files of the test, as a container cgroup does.
/// Replay gets no cgroup. With the file `fixed`, it stops at the bound.
async fn grow() -> (StatusCode, &'static str) {
    let group = std::env::var_os("REPROIT_MEMORY_CGROUP").map(PathBuf::from);
    let mut held = Vec::new();
    loop {
        if Path::new("fixed").exists() && held.len() >= BOUND_CHUNKS {
            return (StatusCode::SERVICE_UNAVAILABLE, "memory pressure");
        }
        held.push(std::hint::black_box(vec![1_u8; CHUNK_BYTES]));
        let used = reproit_engine::memory::peak_bytes().unwrap();
        if let Some(group) = &group {
            std::fs::write(group.join("memory.current"), format!("{used}\n")).unwrap();
        }
        if used >= CAP_BYTES {
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

#[test]
#[ignore = "the app process of the memory pressure test"]
fn app() {
    if std::env::var("REPROIT_MODE").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let router = Router::new().route("/grow", get(grow));
        let router = router.layer(reproit::Layer::new());
        reproit::serve(common::listen().await, router)
            .await
            .unwrap();
    });
}

/// A child process that is killed when the test ends, also on a panic.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs the CLI in `dir` with its output in files, and stops it after
/// `COMMAND_TIME`.
fn reproit(dir: &Path, args: &[&str]) -> (bool, String) {
    let exe = std::env::current_exe().unwrap();
    let name = format!("reproit{}", std::env::consts::EXE_SUFFIX);
    let cli = exe.ancestors().map(|d| d.join(&name)).find(|c| c.is_file());
    let cli = cli.expect("build the CLI first: cargo build -p reproit-cli");
    let out = tempfile::NamedTempFile::new().unwrap();
    let mut command = Command::new(cli);
    command.args(args).current_dir(dir).stdin(Stdio::null());
    command.env("REPROIT_PRIVATE_KEY", &SEAL.1);
    command
        .stdout(out.reopen().unwrap())
        .stderr(out.reopen().unwrap());
    let mut child = Killed(command.spawn().unwrap());
    let deadline = Instant::now() + COMMAND_TIME;
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "reproit {args:?} ran past {COMMAND_TIME:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = std::fs::read_to_string(out.path()).unwrap();
    println!("reproit {}: {}", args.join(" "), text.trim());
    (status.success(), text)
}

fn fix_verdict(dir: &Path, id: &str) -> (String, String) {
    let (_, out) = reproit(dir, &["--json", "fix", id, "--no-sandbox"]);
    let object = out.find('{').zip(out.rfind('}')).map(|(a, b)| &out[a..=b]);
    let json: serde_json::Value = serde_json::from_str(object.unwrap_or("{}")).unwrap();
    let verdict = json["verdict"].as_str().unwrap_or_else(|| panic!("{out}"));
    (
        verdict.to_owned(),
        json["detail"].as_str().unwrap_or("").to_owned(),
    )
}

/// Records GET /grow under the test cgroup, and returns the capture ID.
fn record_pressure(dir: &Path) -> String {
    let group = dir.join("cgroup");
    std::fs::create_dir(&group).unwrap();
    std::fs::write(group.join("memory.max"), format!("{LIMIT_BYTES}\n")).unwrap();
    std::fs::write(group.join("memory.current"), "0\n").unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut command = Command::new(&exe);
    command.args(["--ignored", "--exact", "app", "--nocapture"]);
    command.current_dir(dir).env("REPROIT_MODE", "record");
    command.env("REPROIT_CONFIG", dir.join("reproit.toml"));
    command.env(
        "REPROIT_REDACT_KEY",
        "test-redact-key-0123456789abcdef0123456789abcdef",
    );
    command.env("REPROIT_JOURNAL_DIR", dir.join("journal"));
    command.env("REPROIT_MEMORY_CGROUP", &group);
    let mut app = Killed(command.stdout(Stdio::null()).spawn().unwrap());
    let port = common::app_port(dir, &mut app.0);
    let mut request = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let get = "GET /grow HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
    request.write_all(get.as_bytes()).unwrap();
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&SEAL.1)).unwrap();
    let captures = dir.join(".reproit/captures");
    let deadline = Instant::now() + DEADLINE;
    loop {
        let files = std::fs::read_dir(&captures).into_iter().flatten().flatten();
        let json = files
            .map(|f| f.path())
            .find(|p| p.extension().is_some_and(|e| e == "json"));
        if let Some(path) = json {
            let capture = decode_capture(&opener.open(&std::fs::read(path).unwrap()).unwrap());
            let crash = capture.as_ref().unwrap().crash.clone().unwrap();
            assert_eq!(crash.source, reproit_record::CrashSource::MemoryPressure);
            assert_eq!(crash.memory_limit_bytes, Some(LIMIT_BYTES));
            return capture.unwrap().id.to_string();
        }
        assert!(Instant::now() < deadline, "no memory pressure capture");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_memory_pressure_crash_replays_under_its_recorded_limit_and_a_bounded_503_is_kept() {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let exe = std::env::current_exe().unwrap();
    let start = format!("'{}' --ignored --exact app --nocapture", exe.display());
    let config = format!(
        "[app]\nstart = \"{}\"\n\n[sink]\npublic_key = \"{}\"\n",
        start.replace('\\', "\\\\"),
        SEAL.0
    );
    File::create(dir.join("reproit.toml"))
        .unwrap()
        .write_all(config.as_bytes())
        .unwrap();
    let id = record_pressure(dir);
    let started = Instant::now();
    let (verdict, detail) = fix_verdict(dir, &id);
    assert_eq!(verdict, "still_fails", "{detail}");
    assert!(started.elapsed() < REPLAY_BOUND, "{:?}", started.elapsed());
    let pressure = "reached 90% of the recorded limit of 268435456 bytes";
    assert!(detail.contains(pressure), "{detail}");
    let fixed = dir.join("fixed");
    std::fs::write(&fixed, "").unwrap();
    assert_eq!(fix_verdict(dir, &id).0, "different_failure");
    let (kept, out) = reproit(dir, &["keep", &id, "--expect-failure", "--no-sandbox"]);
    let pinned = "fixed (expected failure: status 503";
    assert!(kept && out.contains(pinned), "{out}");
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    assert!(checked && out.contains(pinned), "{out}");
    std::fs::remove_file(&fixed).unwrap();
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    assert!(!checked && out.contains("FAIL still_fails"), "{out}");
    // A recorded limit above what the app takes: replay runs past its
    // bound, and the verdict names why.
    let kept = dir.join(format!("reproit/kept/{id}.json"));
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&kept).unwrap()).unwrap();
    json["crash"]["memory_limit_bytes"] = (8_u64 << 30).into();
    std::fs::write(&kept, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    let reason = "replay applied the recorded memory limit of 8589934592 bytes, and the app did \
                  not reach 90% of it";
    assert!(!checked && out.contains(reason), "{out}");
}
