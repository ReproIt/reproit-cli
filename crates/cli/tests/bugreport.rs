//! `reproit bugreport`: no value of the app reaches the report, and it works in any project.

use std::path::Path;

use reproit_cli::bugreport::skeleton;
use reproit_cli::last_replay::LastReplay;
use reproit_cli::project::Project;
use reproit_cli::replay::Verdict;
use reproit_engine::{Control, RecordStats, Replayer};
use reproit_proxy::{Backend, Hub, encode_msg};
use reproit_record::{
    Body, Call, Capture, Effect, ErrorIdentity, HttpResponse, Protocol, Reply, TraceLink,
};
use serde_json::{Value, json};

mod common;
use common::{edit_config, reproit, text};
#[allow(dead_code)]
#[path = "show/build.rs"]
mod build;
use build::*;

/// Every planted value holds one of these texts, in any case.
const PLANTED: [&str; 8] =
    ["canary", "alice", "/users/", "/home/", "@corp", "4111111111111111", "hunter2", "sk_live_"];

/// Fictional home folders, which the report must not show.
const MAC_HOME: &str = "/Users/alice"; // private-scan: allow
const LINUX_HOME: &str = "/home/alice"; // private-scan: allow

fn assert_clean(report: &str) {
    let lower = report.to_lowercase();
    for planted in PLANTED {
        assert!(!lower.contains(planted), "{planted} leaked: {report}");
    }
}

fn report(dir: &Path, args: &[&str]) -> Value {
    let out = reproit(dir, &[], &[&["bugreport"], args].concat());
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_clean(&text(&out));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn headers(names: &[&str]) -> Vec<(String, String)> {
    names.iter().map(|name| ((*name).to_owned(), format!("Bearer CANARY-{name}"))).collect()
}

fn body(what: &str) -> Body {
    Body::Text(format!(r#"{{"email":"alice@corp.example","{what}":"CANARY {MAC_HOME}/x"}}"#))
}

fn http() -> Effect {
    let call = Call::Http {
        method: "POST".to_owned(),
        url: "https://alice:hunter2@canary.example/v1/alice?token=CANARY".to_owned(),
        headers: headers(&["Authorization", "X-Tenant"]),
        body: body("card"),
    };
    let reply = Reply::Http {
        status: 402,
        headers: headers(&["Set-Cookie"]),
        body: body("decline"),
        trailers: headers(&["grpc-message"]),
    };
    Effect::new(call, reply)
}

fn planted_capture() -> Capture {
    let rows = pg_rows(
        &["id", "email", "canary_column"],
        &[
            &[Some("4111111111111111"), Some("alice@corp.example"), Some("CANARY")],
            &[Some("2"), None, Some(LINUX_HOME)],
        ],
    );
    let prepared = [encode_msg(b'1', &[]), encode_msg(b'2', &[]), rows].concat();
    let failed = [
        Backend::data_row(&[Some("CANARY")]),
        encode_msg(b'E', b"SERROR\0C23505\0MCANARY\0DKey (email)=(alice@corp.example)\0\0"),
    ]
    .concat();
    let sql = format!(
        "SELECT id, email FROM users WHERE email = $1 AND path = '{MAC_HOME}/x' \
         AND card = 4111111111111111 /* CANARY */ -- alice"
    );
    let mut capture = capture(vec![
        pg(&sql, &["alice@corp.example"], &prepared),
        pg("INSERT INTO users (email) VALUES ('it''s CANARY')", &[], &failed),
        redis(&["set", "session:CANARY", "alice@corp.example"], &bulk("CANARY sk_live_abcdefgh")),
        http(),
        mysql(r#"SELECT a FROM t WHERE b = "CANARY" # alice"#, &[vec![0xFF, 1, 2]]),
        mongo(&bson::doc! {"find": "CANARY", "q": "alice"}, &bson::doc! {"ok": 1, "x": "CANARY"}),
    ]);
    capture.boot = vec![pg("SET ROLE alice; SELECT 1", &[], &pg_rows(&["one"], &[]))];
    capture.name = Some("CANARY of alice".to_owned());
    capture.service = Some("canary-shop".to_owned());
    capture.request.method = "POST".into();
    capture.request.target = "/users/alice?card=4111111111111111".into();
    capture.request.headers = headers(&["Cookie", "X-Request-Id"]);
    capture.request.body = body("password");
    capture.ticks = serde_json::from_value(json!({
        "clock": [1_797_166_490_123.0, 4_111_111_111_111_111.0], "rand": [0.25, 0.5, 0.75],
        "uuid": ["ca9a4100-0000-4000-8000-000000000001"],
        "env": {"CANARY_ENV": "sk_live_abcdefgh", "ALICE_HOME": MAC_HOME, "UNSET": null},
        "auth": [{"sub": "alice", "email": "alice@corp.example", "jti": "CANARY"}, null],
        "values": {"canary_flag": ["CANARY"], "alice_limit": [1, 2],
            "reproit:random/16": ["ca9a4100000000000000000000000000"]},
    }))
    .unwrap();
    let (kind, message) = ("CanaryError".to_owned(), "no alice@corp.example".to_owned());
    let frame = Some(format!("{MAC_HOME}/app/server.js:10"));
    capture.outcome.error = Some(ErrorIdentity { kind, message, frame });
    capture.outcome.response =
        Some(HttpResponse { status: 500, headers: headers(&["X-Trace"]), body: body("trace") });
    capture
}

/// The divergence of a real replay in which only a parameter of the first request call changed.
fn planted_replay(capture: &Capture) -> LastReplay {
    let replayer = Replayer::new(capture.clone(), std::collections::BTreeMap::new());
    replayer.start(capture.op_id.clone(), capture.request.clone(), TraceLink::default());
    let Call::Postgres { steps } = &capture.effects[0].call else { unreachable!() };
    assert!(replayer.replay(&pg_call(&steps[0].sql, &["CANARY hunter2"])).is_none());
    LastReplay::new(capture.id.clone(), Verdict::Diverged, replayer.divergence().as_ref())
}

fn write_manifests(dir: &Path) {
    let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
    let package = json!({"name": "canary-shop", "engines": {"node": ">=24"}, "dependencies": {
        "@reproit/node": "^0.4.8", "pg": "8.13.1", "@canary/private": "1.0.0",
        "redis": "git+https://alice:hunter2@canary.example/redis.git", "express": "1.0.0-alice7"}});
    write("package.json", &package.to_string());
    write(
        "pyproject.toml",
        &format!(
            "[project]\nname = \"canary\"\nrequires-python = \">=3.12\"\ndependencies = \
         [\"psycopg[binary]>=3.1; extra == 'canary'\", \"httpx @ file://{MAC_HOME}/httpx\"]\n"
        ),
    );
    write("uv.lock", "[[package]]\nname = \"psycopg\"\nversion = \"3.2.1\"\n");
    write(
        "Cargo.toml",
        &format!(
            "[package]\nname = \"canary\"\n[dependencies]\nsqlx = {{ version = \"0.8\" }}\n\
         axum = {{ path = \"{MAC_HOME}/axum\" }}\n"
        ),
    );
    write(
        "Canary.csproj",
        "<TargetFramework>net8.0</TargetFramework><PackageReference Include=\"Npgsql\" \
         Version=\"8.0.3\" /><PackageReference Include=\"Canary.Core\" Version=\"1.0\" />",
    );
    write(".env", "DATABASE_URL=postgres://alice:hunter2@canary/db\n");
}

#[tokio::test]
async fn planted_values_never_reach_the_report() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let node = format!("{MAC_HOME}/bin/node");
    let init = ["init", "--", &node, "--key=CANARY"];
    assert!(reproit(dir, &[], &init).status.success());
    edit_config(dir, "no_proxy = \"\"", "no_proxy = \"canary.corp\"\npostgres_tls = \"prefer\"");
    edit_config(dir, "headers = []", "headers = [\"x-canary\", \"x-alice\"]");
    let path = dir.join(".reproit/config.toml");
    let config = std::fs::read_to_string(&path).unwrap()
        + "\n[record]\ncooldown_secs = 5\n[notify]\nslack_webhook_env = \"CANARY_HOOK\"\n\
           [notify.jira]\nurl = \"https://canary.example/x\"\nproject = \"CANARY\"\n\
           email = \"alice@corp.example\"\ntoken_env = \"CANARY\"\n";
    std::fs::write(&path, config).unwrap();
    write_manifests(dir);
    let project = Project::at(dir.to_path_buf()).unwrap();
    let capture = planted_capture();
    project.store.save(&capture).await.unwrap();
    let stats = RecordStats { dropped_incomplete: 2, sink_errors: 1, ..RecordStats::default() };
    project.store.save_stats("host", &stats).await.unwrap();

    planted_replay(&capture).save(&project).unwrap();

    let id = capture.id.as_str();
    let json = report(dir, &[id]);
    let verdict = json!({"capture_id": id, "verdict": "diverged", "startup": false,
        "diverged_at_call": 2, "same_sql_different_params": true});
    assert_eq!(json["replay_verdict"], verdict);
    let saved = std::fs::read_to_string(project.last_replay_path()).unwrap();
    assert_clean(&saved);
    assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), verdict);
    assert_eq!(
        json["capture"]["ticks_summary"],
        json!({"clock": 2, "rand": 3, "uuid": 1, "auth": 2, "env_count": 3, "value_keys_count": 2})
    );
    // A key holds a digest of the values, which can be guessed.
    let printed = json.to_string();
    for effect in capture.boot.iter().chain(&capture.effects) {
        let digest = effect.key.as_str().rsplit(':').next().unwrap();
        assert!(!printed.contains(digest), "{digest}: {printed}");
    }
    assert_eq!(json["reproit_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(json["errors"], json!([]));
    let health = &json["health"];
    assert_eq!((&health["dropped_incomplete"], &health["sink_errors"]), (&json!(2), &json!(1)));
    assert_eq!(
        json["dependencies"],
        json!({
            "package.json": {"@reproit/node": "^0.4.8", "pg": "8.13.1", "(node)": ">=24",
                "redis": "<redacted>", "express": "<redacted>"},
            "pyproject.toml": {"psycopg": ">=3.1", "httpx": "<redacted>", "(python)": ">=3.12"},
            "uv.lock": {"psycopg": "3.2.1"},
            "Cargo.toml": {"sqlx": "0.8"},
            "1.csproj": {"npgsql": "8.0.3", "(target)": "net8.0"},
        })
    );
    let config = &json["config"];
    assert_eq!(config["app"]["command"], json!(["<redacted>", "<redacted>"]));
    assert_eq!(config["app"]["ready_timeout_ms"], 30000);
    assert_eq!(config["sink"], json!({"kind": "local", "path": "<redacted>"}));
    assert_eq!(config["proxy"]["postgres_tls"], "prefer");
    assert_eq!(config["proxy"]["http"], "<redacted>");
    assert_eq!(config["notify"]["jira"]["email"], "<redacted>");
    check_calls(&json["capture"]);

    // The file gets the same bytes, and a kept check is found too.
    project.write_check(&capture).unwrap();
    project.store.remove(&capture.id).await.unwrap();
    let out = reproit(dir, &[], &["bugreport", id, "--out", "report.json"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let file = std::fs::read_to_string(dir.join("report.json")).unwrap();
    assert_clean(&file);
    let file: Value = serde_json::from_str(&file).unwrap();
    assert_eq!(file["capture"]["source"], "kept check");
    assert_eq!(file["capture"]["calls"], json["capture"]["calls"]);

    // Without an ID the latest replay is shown, and one of another capture is not.
    assert_eq!(report(dir, &[])["replay_verdict"], verdict);
    let other = project_capture_with_other_id(&project).await;
    assert_eq!(report(dir, &[&other])["replay_verdict"], Value::Null);
    // The app cannot start, so the old verdict must not stay. The error text quotes the command.
    assert_eq!(reproit(dir, &[], &[&other]).status.code(), Some(2));
    assert_eq!(report(dir, &[])["replay_verdict"], Value::Null);
    // A changed file gives no text of its own.
    std::fs::write(project.last_replay_path(), r#"{"verdict": "CANARY of alice"}"#).unwrap();
    let changed = report(dir, &[]);
    assert_eq!(changed["replay_verdict"], Value::Null);
    let why = "replay: the saved result of the latest replay is not valid";
    assert_eq!(changed["errors"], json!([why]));
}

async fn project_capture_with_other_id(project: &Project) -> String {
    let other = common::failed_capture(1_797_166_490_777, None);
    project.store.save(&other).await.unwrap();
    other.id.to_string()
}

fn check_calls(capture: &Value) {
    assert_eq!((&capture["kind"], &capture["call_count"]), (&json!("failure"), &json!(7)));
    assert_eq!(capture["protocols"], json!(["postgres", "redis", "http", "mysql", "mongo"]));
    assert_eq!(
        capture["request"],
        json!({"method": "POST", "header_names": ["cookie", "x-request-id"]})
    );
    let calls = capture["calls"].as_array().unwrap();
    assert_eq!(calls[0]["phase"], "startup");
    assert_eq!(calls[0]["statements"][0]["sql"], "SET ROLE ?; SELECT ?");
    assert_eq!(calls[1]["phase"], "request");
    assert_eq!(
        calls[1]["statements"][0],
        json!({"sql": "SELECT id, email FROM users WHERE email = $1 AND path = ? AND card = ?",
            "client_messages": ["Parse", "Bind", "Describe", "Execute"]})
    );
    assert_eq!(calls[1]["column_oids"][0].as_array().unwrap().len(), 3);
    assert_eq!(
        calls[1]["reply_messages"],
        json!([
            "ParseComplete",
            "BindComplete",
            "RowDescription",
            "DataRow x2",
            "CommandComplete",
            "ReadyForQuery"
        ])
    );
    assert_eq!(calls[2]["statements"][0]["client_messages"], json!(["Query"]));
    assert_eq!(calls[2]["reply_messages"], json!(["DataRow", "ErrorResponse"]));
    assert_eq!(
        calls[3],
        json!({"n": 4, "phase": "request", "protocol": "redis", "command": "SET"})
    );
    assert_eq!((&calls[4]["method"], &calls[4]["status"]), (&json!("POST"), &json!(402)));
    assert_eq!(calls[4]["header_names"], json!(["authorization", "x-tenant"]));
    assert_eq!(calls[5]["sql"], "SELECT a FROM t WHERE b = ?");
    assert_eq!((&calls[5]["reply"], &calls[6]["command"]), (&json!("ERR"), &json!("find")));
}

#[test]
fn it_works_in_a_half_configured_project() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let first_error = |json: &Value| json["errors"][0].as_str().unwrap().to_owned();
    let none = report(dir, &[]);
    assert!(first_error(&none).contains("reproit init"), "{none}");
    assert_eq!((&none["config"], &none["health"]), (&Value::Null, &Value::Null));
    assert!(none.get("capture").is_none());

    // No capture yet, and an ID that is not there.
    assert!(reproit(dir, &[], &["init"]).status.success());
    let empty = report(dir, &[]);
    assert_eq!((&empty["errors"], &empty["health"]["captures"]), (&json!([]), &json!(0)));
    let id = "f-1797166490009-00000001";
    let out = reproit(dir, &[], &["bugreport", id]);
    assert!(text(&out).contains("capture: it is not in the sink"), "{}", text(&out));
    assert_eq!(reproit(dir, &[], &["bugreport", "nope"]).status.code(), Some(2));

    std::fs::remove_file(dir.join(".reproit/local.key")).unwrap();
    assert_eq!(first_error(&report(dir, &[])), "key: the capture key is missing");

    // Bad settings: a secret on the wrong line, and a number where a text must be.
    let path = dir.join(".reproit/config.toml");
    std::fs::write(
        &path,
        "sk_live_canary = 1\n[app]\ncommand = 4111111111111111\n[sink]\nkind = \"canary\"\n\
         CANARY = \"x\"\n[canary]\nx = 1\n[record]\ncooldown_secs = 9\n",
    )
    .unwrap();
    let bad = report(dir, &[]);
    assert_eq!(first_error(&bad), "config: .reproit/config.toml is not valid");
    assert_eq!(
        bad["config"],
        json!({"<unknown settings>": 2, "app": {"command": "<redacted>"},
            "sink": {"kind": "<redacted>", "<unknown settings>": 1},
            "record": {"cooldown_secs": 9}})
    );
    std::fs::write(&path, "[app]\ncommand = [\"CANARY\n").unwrap();
    let errors = report(dir, &[])["errors"].to_string();
    assert!(errors.contains("TOML syntax error at line 2"), "{errors}");
}

/// Texts that hide the end of a literal, or a value that has no quotes.
#[test]
fn the_sql_skeleton_has_no_values() {
    use Protocol::{Mssql, Mysql, Postgres};
    let cases = [
        (Postgres, "SELECT $1::int, $$CANARY$$, $t$ $$ CANARY $t$", "SELECT $1::int, ?, ?"),
        (Postgres, r"SELECT E'\'CANARY'", "SELECT E <cut>"),
        (Postgres, "SELECT 'CANARY", "SELECT <cut>"),
        (Postgres, "SELECT 1 /* a /* b */ CANARY */", "SELECT ? <cut>"),
        (Postgres, "SELECT \"Name\", \"alice@corp\" FROM t", "SELECT \"Name\", ? FROM t"),
        (Postgres, "SELECT a[1], b #> '{CANARY}'", "SELECT a[?], b #> ?"),
        (
            Postgres,
            "SET LOCAL app.user = CANARY, alice; SELECT 1",
            "SET LOCAL app.user ? ; SELECT ?",
        ),
        (Postgres, "SELECT ARRAY['a]b', 'CANARY'], \"a\"\"CANARY\"", "SELECT ARRAY[?, ?], ?"),
        (Mssql, "SELECT [a]]CANARY], [b]", "SELECT ?, [b]"),
        (Postgres, "UPDATE t SET a = b, c = true", "UPDATE t SET a = b, c = ?"),
        (Mysql, "SELECT `a`, \"CANARY\", 0xCAFE -- alice\n, x", "SELECT `a`, ?, ? , x"),
        (Mysql, "SELECT 5--1", "SELECT ?--?"),
        (Mysql, "SELECT 1 /*!50000 , 'CANARY' */", "SELECT ? <cut>"),
        (Mysql, "SELECT 1 # it's CANARY", "SELECT ?"),
        (
            Mssql,
            "SELECT [a b], [c] FROM t WHERE d = @p0 AND e = N'CANARY'",
            "SELECT ?, [c] FROM t WHERE d = @p0 AND e = N?",
        ),
        (Mssql, "SET NOCOUNT ON; SELECT \"CANARY\"", "SET NOCOUNT ?; SELECT ?"),
        (Postgres, "SELECT 'é', é, 1.5e3, '\u{1F600}CANARY'", "SELECT ?, ?, ?, ?"),
    ];
    for (protocol, sql, want) in cases {
        assert_eq!(skeleton(sql, protocol), want, "{sql}");
    }
    let long = skeleton(&"a, ".repeat(5_000), Postgres);
    assert!(long.len() < 4_100 && long.ends_with("<cut>"), "{}", long.len());
}
