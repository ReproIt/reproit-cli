//! Job queues that no `[env]` name covers: the variables that replay gives the app, what record
//! keeps of them, and a replay whose app adds a job.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;

use reproit_cli::appenv::redis_proxy_env;
use reproit_cli::config::EnvNames;
use reproit_cli::project::Project;
use reproit_cli::queues::{self, StandIns, replay_env, with_shapes};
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

/// The variables of a folder whose `.env` holds `text`.
fn files(text: &str) -> BTreeMap<String, String> {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(".env"), text).unwrap();
    std::fs::write(tmp.path().join(".env.example"), "SAMPLE_URL=redis://real").unwrap();
    if text.contains("FAKE_URL") {
        std::fs::write(tmp.path().join(".env.test"), "FAKE_URL=redis://real").unwrap();
    }
    queues::files(tmp.path())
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
        let shell = vars(&[("ANY_NAME", value)]).into_iter();
        let env = replay_env(shell, files(""), None, (&EnvNames::default(), &[]), stand_ins());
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
        replay_env(vars(shell).into_iter(), files(""), recorded, (&names, &[]), stand_ins())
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

/// What replay sets for an app with these variables in the shell and in `.env`.
fn set(shell: &[(&str, &str)], file: &str, proxied: &[(&str, &str)]) -> BTreeMap<String, String> {
    let names = (&EnvNames::default(), &*vars(proxied));
    let env = replay_env(vars(shell).into_iter(), files(file), None, names, stand_ins());
    env.set.into_iter().filter(|(name, _)| name != "CELERY_BROKER_URL").collect()
}

#[test]
fn replay_sets_the_queue_urls_of_dotenv_files() {
    let file = "\u{feff}# redis://comment\nexport A_URL = \"redis://:pw@real:1/2\" # note\r\n\
                B_URL='amqp://real/v'\nC_URL=redis://real/3 # note\nD_URL: redis://real\n\
                E_URL=redis://${HOST}:${PORT}/0\nF_URL=${X:-rediss://real:1}\n\
                KEY=\"line\nREDIS_HOST=in-a-key\n\"\nREDIS_URL=redis://real/4\n\
                SHELL_URL=redis://real\nAPI=https://api.test\nDATABASE_URL=postgres://real/x\n";
    let want = [
        ("A_URL", "redis://127.0.0.1:3/2"),
        ("B_URL", "amqp://127.0.0.1:4/v"),
        ("C_URL", "redis://127.0.0.1:3/3"),
        ("D_URL", "redis://127.0.0.1:3"),
        ("E_URL", "redis://127.0.0.1:3"),
        ("F_URL", "redis://127.0.0.1:3"),
    ];
    // A variable that is set wins over the file, and one that has a proxy keeps it.
    let shell = [("SHELL_URL", "memory://")];
    let proxied = [("REDIS_URL", "redis://127.0.0.1:9")];
    assert_eq!(set(&shell, file, &proxied), BTreeMap::from_iter(vars(&want)));
    // Without a proxy, the app would load the real one from the file.
    assert_eq!(set(&[], file, &[])["REDIS_URL"], "redis://127.0.0.1:3/4");
    // Another file can hold the queue that `.env` replaces. A template is no file of the app.
    assert_eq!(files("FAKE_URL=memory://")["FAKE_URL"], "redis://real");
    assert_eq!(files("").get("SAMPLE_URL"), None);
}

#[test]
fn replay_points_the_host_and_port_of_a_queue_at_a_stand_in() {
    let (redis, amqp) = (Some(("127.0.0.1", "3")), Some(("127.0.0.1", "4")));
    for (prefix, port, want) in [
        ("REDIS_", "6380", redis),
        ("bullmq_", "57302", redis),
        ("CACHE_", "6379", redis),
        ("RABBITMQ_", "5673", amqp),
        ("BROKER_", "5672", amqp),
        ("SMTP_", "587", None),
        ("DATABASE_", "5432", None),
        ("PG", "5432", None),
        ("POSTGRES_QUEUE_", "5432", None),
        ("", "6379", None),
    ] {
        for end in ["HOST", "HOSTNAME"] {
            let (host, port_name) = (format!("{prefix}{end}"), format!("{prefix}PORT"));
            let file = format!("{port_name}={port}\n");
            let got = set(&[(&host, "real")], &file, &[]);
            let want = want.map(|(ip, port)| [(host.as_str(), ip), (port_name.as_str(), port)]);
            let want = want.map_or(BTreeMap::new(), |pair| BTreeMap::from_iter(vars(&pair)));
            assert_eq!(got, want, "{prefix}");
        }
    }
    let alone = |name, value| set(&[(name, value)], "", &[]).remove(name);
    // The app can take the standard port from its code, so no address with a server is safe.
    assert_eq!(alone("REDIS_HOST", "real").as_deref(), Some("reproit-replay.invalid"));
    assert_eq!(alone("REDIS_PORT", "6379").as_deref(), Some("3"));
    assert_eq!(alone("BULL_BOARD_PORT", "3000"), None);
    assert_eq!(alone("QUEUE_HOST", "https://sqs.test"), None);
}

#[test]
fn the_tag_goes_to_each_redis_listener_and_to_no_other() {
    let [a, b] = [stand_ins().redis, stand_ins().amqp].map(Some);
    let value = |proxies| redis_proxy_env(proxies).1;
    assert_eq!(redis_proxy_env([a, b]).0, "REPROIT_REDIS_PROXY");
    assert_eq!(value([a, b]), "127.0.0.1:3,127.0.0.1:4");
    assert_eq!((value([a, None]), value([None, None])), ("127.0.0.1:3".into(), String::new()));
}

/// A variable as a dotenv loader gives it: `.env` does not override one that is set.
fn loaded(name: &str) -> Option<String> {
    let line = |text: String| {
        let value = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('='));
        value.map(str::to_owned)
    };
    std::env::var(name).ok().or_else(|| line(std::fs::read_to_string(".env").ok()?))
}

/// Sends the commands of `SEND_ENV` to the queue in the request, then answers.
#[test]
fn app() {
    let Ok(send) = std::env::var(SEND_ENV) else { return };
    let status: u16 = std::env::var(STATUS_ENV).unwrap().parse().unwrap();
    let proxies = std::env::var("REPROIT_REDIS_PROXY").unwrap();
    let jobs = match loaded("JOBS") {
        Some(url) => {
            let url = url.strip_prefix("redis://").unwrap();
            url.rsplit('@').next().unwrap().split('/').next().unwrap().to_owned()
        }
        None => format!("{}:{}", loaded("QUEUE_HOST").unwrap(), loaded("QUEUE_PORT").unwrap()),
    };
    assert_eq!(proxies.split(',').count(), 2, "{proxies}");
    common::serve(16, |_| {
        let mut queue = TcpStream::connect(&jobs).unwrap();
        // The live broker of the test never answers.
        queue.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
        queue.write_all(format!("{send}\nQUIT\n").as_bytes()).unwrap();
        let mut replies = String::new();
        let _ = queue.read_to_string(&mut replies);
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

/// The queue has no URL in the shell: an app loads it from `.env`, or takes a host and a port.
#[tokio::test]
async fn a_queue_in_a_dotenv_file_or_a_host_and_port_stays_off_the_live_broker() {
    let live = TcpListener::bind("127.0.0.1:0").unwrap();
    live.set_nonblocking(true).unwrap();
    let port = live.local_addr().unwrap().port().to_string();
    let pair = format!("QUEUE_HOST=127.0.0.1\nQUEUE_PORT={port}\n");
    let shell = [("QUEUE_HOST", "127.0.0.1"), ("QUEUE_PORT", port.as_str())];
    let url = format!("JOBS=redis://:pw@127.0.0.1:{port}/1\n");
    for (file, shell, names) in [
        (url.as_str(), &[][..], &["JOBS"][..]),
        (&pair, &[], &["QUEUE_HOST", "QUEUE_PORT"]),
        ("", &shell, &["QUEUE_HOST", "QUEUE_PORT"]),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let id = project(tmp.path()).await.1.id.to_string();
        std::fs::write(tmp.path().join(".env"), file).unwrap();
        let env = [&[(SEND_ENV, "LPUSH celery a"), (STATUS_ENV, "200")][..], shell].concat();
        let out = reproit(tmp.path(), &env, &[&id, "--json"]);
        assert!(live.accept().is_err(), "{names:?}: the replay reached the live broker");
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["queue"], json!({"messages": 1, "variables": names}), "{json}");
        assert!(!text(&out).contains("pw"), "{}", text(&out));
    }
}
