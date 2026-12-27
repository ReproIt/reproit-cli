//! Job queues that no `[env]` name covers: the variables that replay gives the app, what record
//! keeps of them, and a replay whose app adds a job.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;

use reproit_cli::appenv::redis_proxy_env;
use reproit_cli::config::EnvNames;
use reproit_cli::project::Project;
use reproit_cli::queues::{StandIns, replay_env, with_shapes};
use reproit_record::Capture;
use serde_json::{Value, json};

mod common;
use common::{failed_capture, reproit, text};

/// The commands that `app` sends to `$JOBS`, one per line. Unset, `app` does nothing.
const SEND_ENV: &str = "REPROIT_TEST_QUEUE_SEND";
/// The status that `app` answers.
const STATUS_ENV: &str = "REPROIT_TEST_QUEUE_STATUS";

fn stand_ins() -> StandIns {
    let at = |port| SocketAddr::from(([127, 0, 0, 1], port));
    StandIns { redis: at(3), amqp: at(4) }
}

fn vars(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
}

/// No form of a queue URL may leave a real host in the variable, whatever its name is.
#[test]
fn replay_points_every_queue_url_at_a_stand_in() {
    let table = [
        ("redis://:pw@real:6379/1", "redis://127.0.0.1:3/1"),
        ("REDIS://real", "redis://127.0.0.1:3"),
        ("redis://", "redis://127.0.0.1:3"),
        ("redis://:a@b,c;d@real:1/0", "redis://127.0.0.1:3/0"),
        ("redis://:a/b@real:1/0", "redis://127.0.0.1:3/b@real:1/0"),
        ("rediss://u:p@real:6380/0?ssl_cert_reqs=none&db=2", "redis://127.0.0.1:3/0?db=2"),
        ("redis://real/0?host=other", "redis://127.0.0.1:3/0"),
        ("redis+socket:///run/redis.sock?virtual_host=1", "redis://127.0.0.1:3"),
        ("amqps://u:p@real/vh", "amqp://127.0.0.1:4/vh"),
        ("pyamqp://guest@real//", "amqp://127.0.0.1:4//"),
        ("amqp://a:5672,b:5672/vh", "amqp://127.0.0.1:4/vh"),
        ("amqp://a//;amqp://b//", "amqp://127.0.0.1:4//;amqp://127.0.0.1:4//"),
        ("redis://a:1/0,redis://b:2/0", "redis://127.0.0.1:3/0,redis://127.0.0.1:3/0"),
        (r#"{"url":"redis://real:1","n":1}"#, r#"{"url":"redis://127.0.0.1:3","n":1}"#),
        ("sentinel://a:26379/0;sentinel://b", "sentinel://127.0.0.1:1/0;sentinel://127.0.0.1:1"),
        ("nats://real:4222", "nats://127.0.0.1:1"),
    ];
    for (value, want) in table {
        let env = replay_env(
            vars(&[("ANY_NAME", value)]).into_iter(),
            None,
            &EnvNames::default(),
            stand_ins(),
        );
        assert_eq!(env.set[0], ("ANY_NAME".to_owned(), want.to_owned()), "{value}");
        assert_eq!(env.known, ["ANY_NAME"]);
    }
}

#[test]
fn replay_leaves_other_variables_and_sets_the_celery_broker() {
    let names = EnvNames { redis: "CACHE".into(), ..EnvNames::default() };
    let shell = [
        ("CACHE", "redis://real"),
        ("AMQP_URL", "amqp://real"),
        ("API", "https://api.test/x"),
        ("CELERY_RESULT_BACKEND", "db+postgresql://real/x"),
        ("PLAIN", "redis"),
    ];
    let set = |shell: &[(&str, &str)], recorded: Option<&BTreeMap<String, String>>| {
        replay_env(vars(shell).into_iter(), recorded, &names, stand_ins())
    };
    // The `[env]` names are the business of the proxies. Celery takes its broker from this
    // variable first, so a broker that only the code names is not reached.
    let env = set(&shell, None);
    let celery = |url: &str| vars(&[("CELERY_BROKER_URL", url)]);
    assert_eq!(env.set, celery("amqp://127.0.0.1:4//"));
    assert!(env.known.is_empty(), "{env:?}");
    assert_eq!(set(&[("CELERY_BROKER_URL", "memory://")], None).set, vars(&[]));
    // A machine without the variable gets it from the capture.
    let recorded = with_shapes(
        BTreeMap::new(),
        vars(&[
            ("CELERY_BROKER_URL", "redis://:secret@real:6379/1?x=1"),
            ("CACHE", "redis://real/5"),
            ("ODD", "redis://:a/b@real/0"),
        ])
        .into_iter(),
        &names,
    );
    let want = [("CELERY_BROKER_URL", "redis:///1"), ("ODD", "redis:///")];
    assert_eq!(recorded, BTreeMap::from_iter(vars(&want)));
    let want = [("CELERY_BROKER_URL", "redis://127.0.0.1:3/1"), ("ODD", "redis://127.0.0.1:3/")];
    assert_eq!(set(&[], Some(&recorded)).set, vars(&want));
}

#[test]
fn the_tag_goes_to_each_redis_listener_and_to_no_other() {
    let [a, b] = [stand_ins().redis, stand_ins().amqp].map(Some);
    let value = |proxies| redis_proxy_env(proxies).1;
    assert_eq!(redis_proxy_env([a, b]).0, "REPROIT_REDIS_PROXY");
    assert_eq!(value([a, b]), "127.0.0.1:3,127.0.0.1:4");
    assert_eq!((value([a, None]), value([None, None])), ("127.0.0.1:3".into(), String::new()));
}

/// Sends the commands of `SEND_ENV` to the queue in the request, then answers.
#[test]
fn app() {
    let Ok(send) = std::env::var(SEND_ENV) else { return };
    let status: u16 = std::env::var(STATUS_ENV).unwrap().parse().unwrap();
    let proxies = std::env::var("REPROIT_REDIS_PROXY").unwrap();
    let jobs = std::env::var("JOBS").unwrap();
    let jobs = jobs.strip_prefix("redis://").unwrap().split('/').next().unwrap();
    assert!(proxies.split(',').count() == 2 && proxies.ends_with(jobs), "{proxies} {jobs}");
    common::serve(16, |_| {
        let mut queue = TcpStream::connect(jobs).unwrap();
        queue.write_all(format!("{send}\nQUIT\n").as_bytes()).unwrap();
        let mut replies = String::new();
        queue.read_to_string(&mut replies).unwrap();
        (status, Some(json!({"status": status, "error": null})), replies)
    });
}

async fn project(dir: &Path) -> (Project, Capture) {
    let exe = std::env::current_exe().unwrap().display().to_string();
    let args = ["init", "--", &exe, "--exact", "app", "--nocapture", "--", "--port", "8000"];
    assert!(reproit(dir, &[], &args).status.success());
    let project = Project::at(dir.to_path_buf()).unwrap();
    let capture = failed_capture(1_797_166_490_000, None);
    project.store.save(&capture).await.unwrap();
    (project, capture)
}

/// The real broker listens, and a replay that adds a job must not connect to it. The report says
/// what the stand-in took.
#[tokio::test]
async fn a_replayed_publish_stays_off_the_live_broker_and_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (project, capture) = project(dir).await;
    let id = capture.id.as_str();
    let live = TcpListener::bind("127.0.0.1:0").unwrap();
    live.set_nonblocking(true).unwrap();
    let url = format!("redis://:pw@{}/1", live.local_addr().unwrap());
    let env = |status| [(SEND_ENV, "LPUSH celery a"), (STATUS_ENV, status), ("JOBS", url.as_str())];
    for (status, code, want) in [("500", 1, "still_fails"), ("200", 0, "fixed")] {
        let out = reproit(dir, &env(status), &[id, "--json"]);
        assert_eq!(out.status.code(), Some(code), "{}", text(&out));
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!((&json["result"], &json["upstream_sockets"]), (&json!(want), &json!(0)));
        assert_eq!(json["queue"], json!({"messages": 1, "variables": ["JOBS"]}), "{json}");
    }
    project.write_check(&capture).unwrap();
    for args in [&["check"][..], &[id]] {
        let shown = text(&reproit(dir, &env("200"), args));
        assert!(shown.contains("a local stand-in took 1 message, and nothing went"), "{shown}");
    }
    let err = live.accept().expect_err("the replay connected to the live broker");
    assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
}

/// A task state that the app read in production is not in the capture. An empty reply could turn
/// the failure into a false `fixed`.
#[tokio::test]
async fn a_replay_that_reads_from_the_queue_is_never_fixed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let id = project(dir).await.1.id.to_string();
    let env = [(SEND_ENV, "GET celery-task-meta-1"), (STATUS_ENV, "200"), ("JOBS", "redis://x")];
    let out = reproit(dir, &env, &[&id]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("the app sent GET to a job queue (JOBS)"), "{}", text(&out));
}
