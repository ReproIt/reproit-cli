//! Many replays at the same time must give each app its own port. The app is this test binary
//! again: it binds late, as a real app does, and notes each port that it finds taken.
//!
//! `REPROIT_PORT_ROUNDS` sets how often the 16 replays run.

use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use reproit_cli::project::Project;

mod common;

const REPLAYS: usize = 16;
/// The file that the apps note a taken port in. Unset, `fake_app` does nothing.
const CLASHES: &str = "REPROIT_TEST_CLASHES";
/// The time from the start of the app to its bind, in which the ports of the others are chosen.
const BIND_DELAY: Duration = Duration::from_millis(300);

async fn project(dir: &Path) -> String {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let argv = ["init", "--", &exe, "--exact", "fake_app", "--nocapture", "--", "--port", "8000"];
    assert!(common::reproit(dir, &[], &argv).status.success());
    let capture = common::failed_capture(1_797_166_490_000, None);
    Project::at(dir.to_path_buf()).unwrap().store.save(&capture).await.unwrap();
    capture.id.to_string()
}

#[tokio::test]
async fn sixteen_replays_at_once_never_share_a_port() {
    let rounds: usize =
        std::env::var("REPROIT_PORT_ROUNDS").map_or(3, |text| text.parse().unwrap());
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("clashes");
    std::fs::write(&log, "").unwrap();
    let mut projects = Vec::new();
    for at in 0..REPLAYS {
        let dir = tmp.path().join(at.to_string());
        std::fs::create_dir(&dir).unwrap();
        let id = project(&dir).await;
        projects.push((dir, id));
    }
    let mut wrong = Vec::new();
    for round in 0..rounds {
        let running: Vec<_> = projects
            .iter()
            .map(|(dir, id)| {
                Command::new(env!("CARGO_BIN_EXE_reproit"))
                    .arg(id)
                    .current_dir(dir)
                    .env_remove("REPROIT_KEY")
                    .env(CLASHES, &log)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for child in running {
            let out = child.wait_with_output().unwrap();
            if !out.status.success() || !common::text(&out).contains("fixed") {
                wrong.push(format!("round {round}: {}", common::text(&out)));
            }
        }
    }
    let taken = std::fs::read_to_string(&log).unwrap();
    let clashed = taken.lines().count();
    println!(
        "{} replays, {clashed} port clashes, {} wrong verdicts",
        rounds * REPLAYS,
        wrong.len()
    );
    assert!(clashed == 0 && wrong.is_empty(), "ports {taken:?}\n{}", wrong.join("\n"));
}

/// The app under replay. It runs only when `reproit` starts this binary with `CLASHES` set.
#[test]
fn fake_app() {
    let Ok(clashes) = std::env::var(CLASHES) else { return };
    std::thread::sleep(BIND_DELAY);
    let port = common::app_port();
    // `serve` binds too, so this checks first and frees the port for it.
    if let Err(err) = TcpListener::bind(("127.0.0.1", port)) {
        let mut log = std::fs::OpenOptions::new().append(true).open(clashes).unwrap();
        writeln!(log, "{port}").unwrap();
        eprintln!("{err}");
        std::process::exit(1);
    }
    common::serve(32, |_| (200, Some(serde_json::json!({"status": 200})), String::new()));
}

/// The folder where the holders write their ports. Unset, `port_holder` does nothing.
const HOLD: &str = "REPROIT_TEST_HOLD";
const HELD_EACH: usize = 100;

/// 16 processes hold 100 ports each at the same time, so 1,600 of the range are taken at once.
#[test]
fn processes_that_hold_ports_at_once_get_distinct_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let holders: Vec<_> = (0..REPLAYS)
        .map(|_| {
            Command::new(&exe)
                .args(["--exact", "port_holder"])
                .env(HOLD, tmp.path())
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut holder in holders {
        assert!(holder.wait().unwrap().success());
    }
    let mut all: Vec<u16> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .flat_map(|ports| ports.lines().map(|port| port.parse().unwrap()).collect::<Vec<_>>())
        .collect();
    assert_eq!(all.len(), REPLAYS * HELD_EACH);
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), REPLAYS * HELD_EACH, "two processes held one port");
}

/// Holds its ports until every holder has its own, so that all are held at once.
#[test]
fn port_holder() {
    let Ok(dir) = std::env::var(HOLD) else { return };
    let dir = Path::new(&dir);
    let ports = reproit_cli::app_ports::lease_ports(HELD_EACH).unwrap();
    let text: Vec<String> = ports.iter().map(|port| port.number().to_string()).collect();
    let part = dir.join(format!("{}.part", std::process::id()));
    std::fs::write(&part, text.join("\n")).unwrap();
    std::fs::rename(&part, part.with_extension("ports")).unwrap();
    let ready = || {
        let names = std::fs::read_dir(dir).unwrap().map(|file| file.unwrap().path());
        names.filter(|path| path.extension().is_some_and(|e| e == "ports")).count()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while ready() < REPLAYS {
        assert!(std::time::Instant::now() < deadline, "only {} holders", ready());
        std::thread::sleep(Duration::from_millis(20));
    }
    // Others may still count this file, so the ports stay held a little longer.
    std::thread::sleep(Duration::from_millis(500));
}
