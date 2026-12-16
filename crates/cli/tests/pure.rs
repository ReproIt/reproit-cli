//! Tables for the pure parts: config, URLs, argument dispatch, and key resolution.

use std::net::SocketAddr;
use std::path::PathBuf;

use reproit_cli::cli::{Command, Invocation, parse};
use reproit_cli::config::{CLOUD_URL, Config, SinkKind, find_root};
use reproit_cli::init::config_text;
use reproit_cli::key::key_hex;
use reproit_cli::request::encode;
use reproit_cli::system::{ServiceSpec, load, parse_flag};
use reproit_cli::urls::DepUrl;
use reproit_record::{Body, HttpRequest, OpId};

const NOTIFY: &str = "[notify]\nslack_webhook_env = \"SLACK\"\n\
    [notify.linear]\napi_key_env = \"K\"\nteam_id = \"t\"\n\
    [notify.jira]\nurl = \"https://x.io\"\nproject = \"P\"\nemail = \"e\"\ntoken_env = \"T\"";
const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

#[test]
fn config_table() {
    let ok: &[&str] = &[
        "",
        "[app]\ncommand = [\"node\", \"server.js\"]\nport_env = \"APP_PORT\"",
        "[proxy]\ncontrol = \"127.0.0.1:0\"\nhttp = \"[::1]:7411\"",
        "[sink]\nkind = \"s3\"\nbucket = \"b\"\nendpoint = \"http://minio:9000\"\nprefix = \"p/\"",
        "[redact]\nheaders = [\"x-secret\"]\nfields = [\"ssn\"]",
        "[record]\nupstream_timeout_secs = 3600",
        NOTIFY,
    ];
    for text in ok {
        Config::parse(text).unwrap_or_else(|err| panic!("{text:?}: {err:#}"));
    }
    let bad: &[(&str, &str)] = &[
        ("[app]\nunknown = 1", "unknown field"),
        ("[nope]", "unknown field"),
        ("[app]\ncommand = [\"\"]", "empty argument"),
        ("[app]\nport_env = \"1PORT\"", "environment variable name"),
        ("[env]\ndatabase = \"DB URL\"", "environment variable name"),
        ("[app]\nready_timeout_ms = 0", "must be 1 to"),
        ("[app]\nrequest_timeout_ms = 600001", "must be 1 to"),
        ("[proxy]\nidle_timeout_secs = 0", "must be 1 to"),
        ("[proxy]\nidle_timeout_secs = 604801", "must be 1 to"),
        ("[record]\nupstream_timeout_secs = 3601", "must be 1 to 3600"),
        ("[proxy]\nhttp = \"localhost:7411\"", "not an ip:port"),
        ("[sink]\nkind = \"s3\"", "needs a bucket"),
        ("[sink]\nkind = \"s3\"\nbucket = \"b\"\nendpoint = \"minio\"", "http://"),
        ("[sink]\nkind = \"ftp\"", "unknown variant"),
        ("[sink]\nbucket = \"b\"", "need kind = \"s3\""),
        ("[sink]\npath = \"\"", "path is empty"),
        ("[app]\ncommand = \"node\"", "invalid type"),
        ("[notify]\nslack_webhook = \"https://hooks\"", "unknown field"),
        ("[notify]\nslack_webhook_env = \"A B\"", "environment variable name"),
        (
            "[notify.linear]\napi_key_env = \"K\"\nteam_id = \"t\"\nurl = \"http://x.io\"",
            "https://",
        ),
    ];
    for (text, want) in bad {
        let err = format!("{:#}", Config::parse(text).expect_err(text));
        assert!(err.contains(want), "{text:?}: {err}");
    }
}

#[test]
fn defaults_and_template_agree() {
    let defaults = Config::parse("").unwrap();
    assert_eq!(defaults.app.port_env, "PORT");
    assert_eq!(defaults.app.ready_timeout_ms, 30_000);
    assert_eq!(defaults.env.database, "DATABASE_URL");
    assert_eq!(defaults.proxy.control, "127.0.0.1:7410");
    assert_eq!(defaults.proxy.idle_timeout_secs, 300);
    let set = Config::parse("[proxy]\nidle_timeout_secs = 9").unwrap();
    assert_eq!(set.proxy.idle_timeout_secs, 9);
    assert_eq!(defaults.sink.kind, SinkKind::Local);
    assert_eq!(defaults.sink.path, ".reproit/captures");
    // The template that init writes parses to the defaults plus its command.
    let argv = vec!["node".to_owned(), "a \"b\".js".to_owned()];
    let written = Config::parse(&config_text(&argv).unwrap()).unwrap();
    assert_eq!(written.app.command, argv);
    // Init writes six distinct ports that were free, so two projects do not collide.
    let mut written = Config::parse(&config_text(&[]).unwrap()).unwrap();
    let p = &written.proxy;
    let ports = [&p.control, &p.http, &p.postgres, &p.redis, &p.mysql, &p.mongodb];
    let ports: std::collections::BTreeSet<u16> =
        ports.iter().map(|a| a.parse::<SocketAddr>().unwrap().port()).collect();
    assert!(ports.len() == 6 && !ports.contains(&0), "{ports:?}");
    assert!(ports.iter().all(|p| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok()));
    written.proxy = Config::parse("").unwrap().proxy;
    assert_eq!(written, defaults);
}

#[test]
fn url_rewrite_table() {
    let proxy: SocketAddr = "127.0.0.1:7412".parse().unwrap();
    let table: &[(&str, &str, &str)] = &[
        (
            "postgres://user:p%40ss@db.internal:6543/app?sslmode=disable",
            "db.internal:6543",
            "postgres://user:p%40ss@127.0.0.1:7412/app?sslmode=disable",
        ),
        ("postgresql://u@db/app", "db:5432", "postgresql://u@127.0.0.1:7412/app"),
        ("postgres://u:p@w@[::1]:5433/db", "[::1]:5433", "postgres://u:p@w@127.0.0.1:7412/db"),
        ("postgres://[fe80::1]/db", "[fe80::1]:5432", "postgres://127.0.0.1:7412/db"),
        ("redis://:secret@cache:6380/2", "cache:6380", "redis://:secret@127.0.0.1:7412/2"),
        ("redis://cache", "cache:6379", "redis://127.0.0.1:7412"),
        ("rediss://cache?x=1#f", "cache:6379", "rediss://127.0.0.1:7412?x=1#f"),
    ];
    for (url, upstream, rewritten) in table {
        let parsed = DepUrl::parse(url).unwrap_or_else(|err| panic!("{url}: {err:#}"));
        assert_eq!(parsed.upstream(), *upstream, "{url}");
        assert_eq!(parsed.with_addr(proxy), *rewritten, "{url}");
    }
    for bad in [
        "db:5432",
        "postgres:///db?host=/tmp",
        "postgres://db:99999/x",
        "postgres://db:0/x",
        "http://web/x",
        "postgres://[::1/db",
        "postgres://[::1]x/db",
    ] {
        assert!(DepUrl::parse(bad).is_err(), "{bad} should fail");
    }
}

#[test]
fn upstream_tls_and_plaintext_app_url() {
    let proxy: SocketAddr = "127.0.0.1:7412".parse().unwrap();
    // (inherited URL, needs TLS upstream, URL for the app)
    let table: &[(&str, bool, &str)] = &[
        ("postgres://db/a", false, "postgres://127.0.0.1:7412/a"),
        ("postgres://db/a?sslmode=prefer", false, "postgres://127.0.0.1:7412/a?sslmode=prefer"),
        ("postgres://db/a?sslmode=disable", false, "postgres://127.0.0.1:7412/a?sslmode=disable"),
        (
            "postgresql://db/a?sslmode=require",
            true,
            "postgresql://127.0.0.1:7412/a?sslmode=disable",
        ),
        (
            "postgres://u:p@db/a?x=1&sslmode=verify-full&sslrootcert=ca.pem#f",
            true,
            "postgres://u:p@127.0.0.1:7412/a?x=1&sslmode=disable&sslrootcert=ca.pem#f",
        ),
        ("postgres://db/a?sslmode=verify-ca", true, "postgres://127.0.0.1:7412/a?sslmode=disable"),
        ("postgres://db/a#sslmode=require", false, "postgres://127.0.0.1:7412/a#sslmode=require"),
        ("redis://cache/0", false, "redis://127.0.0.1:7412/0"),
        ("rediss://:pw@cache:6380/1", true, "redis://:pw@127.0.0.1:7412/1"),
        ("mysql://db/a?ssl-mode=PREFERRED", false, "mysql://127.0.0.1:7412/a?ssl-mode=PREFERRED"),
        (
            "mysql://db/a?ssl-mode=REQUIRED&x=1",
            true,
            "mysql://127.0.0.1:7412/a?ssl-mode=DISABLED&x=1",
        ),
        ("mysql://db/a?sslmode=require", true, "mysql://127.0.0.1:7412/a?sslmode=disable"),
        ("mysql://db/a?ssl=true", true, "mysql://127.0.0.1:7412/a?ssl=false"),
        ("mongodb://m", false, "mongodb://127.0.0.1:7412/?directConnection=true"),
        (
            "mongodb://u:p@m/s?tls=true&tlsCAFile=x&authSource=admin&directConnection=false",
            true,
            "mongodb://u:p@127.0.0.1:7412/s?authSource=admin&directConnection=true",
        ),
        (
            "mongodb://m/s?ssl=true&authMechanism=SCRAM-SHA-256",
            true,
            "mongodb://127.0.0.1:7412/s?directConnection=true",
        ),
    ];
    for (url, tls, app) in table {
        let parsed = DepUrl::parse(url).unwrap();
        assert_eq!(parsed.wants_tls(), *tls, "{url}");
        assert_eq!(parsed.app_url(proxy), *app, "{url}");
    }
    let replay = DepUrl::parse("mongodb://u:p@m/s?authSource=a").unwrap().without_mongo_login();
    assert_eq!(replay.app_url(proxy), "mongodb://127.0.0.1:7412/s?directConnection=true");
    for bad in ["mongodb+srv://u@cluster.example.net/s", "mongodb://a:1,b:2/s"] {
        assert!(DepUrl::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn upstream_ca_must_exist() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".reproit")).unwrap();
    std::fs::write(tmp.path().join(".reproit/config.toml"), "[proxy]\nupstream_ca = \"ca.pem\"")
        .unwrap();
    let err = format!("{:#}", Config::load(tmp.path()).unwrap_err());
    assert!(err.contains("upstream_ca"), "{err}");
    std::fs::write(tmp.path().join("ca.pem"), "").unwrap();
    let config = Config::load(tmp.path()).unwrap();
    assert_eq!(config.proxy.upstream_ca.as_deref(), Some("ca.pem"));
}

fn args(list: &[&str]) -> Vec<String> {
    std::iter::once("reproit").chain(list.iter().copied()).map(str::to_owned).collect()
}

#[test]
fn id_versus_subcommand_dispatch() {
    let id = "f-1797166492921-18bb0d50";
    let keep = |name: Option<&str>, answer: &[&str], update| Command::Keep {
        id: id.into(),
        name: name.map(Into::into),
        services: vec![],
        answer: answer.iter().map(|a| (*a).to_owned()).collect(),
        update,
    };
    let replay = parse(&args(&[id, "--answer", "pg:select:3fa2c4e1b0d9", "a.json", "--json"]));
    match replay.unwrap() {
        Invocation::Replay { id: got, answers, json } => {
            assert_eq!(got.as_str(), id);
            let want = vec![("pg:select:3fa2c4e1b0d9".to_owned(), PathBuf::from("a.json"))];
            assert_eq!(answers, want);
            assert!(json);
        }
        other @ Invocation::Command(_) => panic!("{other:?}"),
    }
    let table: &[(&[&str], Command)] = &[
        (&["list"], Command::List { kept: false, all: false, success: false, json: false }),
        (
            &["bugs", "--kept", "--success"],
            Command::List { kept: true, all: false, success: true, json: false },
        ),
        (
            &["list", "--all", "--json"],
            Command::List { kept: false, all: true, success: false, json: true },
        ),
        (&["check", "--json"], Command::Check { json: true, report: false, services: vec![] }),
        (&["keep", id], keep(None, &[], false)),
        (&["keep", id, "--name", "no coupon"], keep(Some("no coupon"), &[], false)),
        (
            &["keep", "--update", id, "--answer", "http:get:3fa2c4e1b0d9", "a.json"],
            keep(None, &["http:get:3fa2c4e1b0d9", "a.json"], true),
        ),
        (&["rename", id, ""], Command::Rename { id: id.into(), name: String::new() }),
        (&["remove", id], Command::Remove { id: id.into(), kept_only: false, json: false }),
        (
            &["remove", id, "--kept-only", "--json"],
            Command::Remove { id: id.into(), kept_only: true, json: true },
        ),
        (&["mcp"], Command::Mcp),
        (
            &["proxy", "--", "node", "-e", "1"],
            Command::Proxy { argv: vec!["node".into(), "-e".into(), "1".into()] },
        ),
        (&["init", "--force"], Command::Init { force: true, cloud: None, argv: vec![] }),
        (
            &["init", "--cloud", "--", "node"],
            Command::Init {
                force: false,
                cloud: Some(CLOUD_URL.into()),
                argv: vec!["node".into()],
            },
        ),
        (
            &["init", "--cloud", "https://vault.example.com"],
            Command::Init {
                force: false,
                cloud: Some("https://vault.example.com".into()),
                argv: vec![],
            },
        ),
        (
            &["create", "-", "--json"],
            Command::Create { spec: "-".into(), name: None, success: false, json: true },
        ),
        (
            &["create", "s.json", "--success", "--name", "ok"],
            Command::Create {
                spec: "s.json".into(),
                name: Some("ok".into()),
                success: true,
                json: false,
            },
        ),
        (
            &["trace", "t1", "--service", "a=.", "--json"],
            Command::Trace {
                id: "t1".into(),
                services: vec!["a=.".into()],
                answer: vec![],
                json: true,
            },
        ),
    ];
    for (list, want) in table {
        assert_eq!(parse(&args(list)).unwrap(), Invocation::Command(want.clone()), "{list:?}");
    }
    // Near misses of an ID are not replays, and a lone --answer value is an error.
    for list in [
        &["f-179716649292-18bb0d50"][..],
        &["f-1797166492921-18BB0D50"],
        &[id, "--answer", "pg:select:3fa2c4e1b0d9"],
        &["keep", id, "--answer", "pg:select:3fa2c4e1b0d9"],
        &["list", "--kept", "--all"],
        &[],
    ] {
        assert!(parse(&args(list)).is_err(), "{list:?}");
    }
}

#[test]
fn key_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let nested = root.join("src/deep");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(root.join(".reproit")).unwrap();
    // No config yet: no root.
    assert_eq!(find_root(&nested), None);
    std::fs::write(root.join(".reproit/config.toml"), "").unwrap();
    let found = find_root(&nested).unwrap();
    assert_eq!(found, root);
    // Neither source: the error names both and asks for the shared key, never a new one.
    let err = format!("{:#}", key_hex(None, &found).unwrap_err());
    assert!(err.contains("export REPROIT_KEY=") && err.contains("local.key"), "{err}");
    assert!(!err.contains("reproit init"), "{err}");
    // The file is found from the walked-up root.
    std::fs::write(root.join(".reproit/local.key"), format!("{KEY}\n")).unwrap();
    assert_eq!(key_hex(None, &found).unwrap(), KEY);
    // The environment wins over the file.
    let env_key = "ff".repeat(32);
    assert_eq!(key_hex(Some(env_key.clone()), &found).unwrap(), env_key);
    // A bad key fails closed and names its source.
    let err = format!("{:#}", key_hex(Some("abc".into()), &found).unwrap_err());
    assert!(err.contains("REPROIT_KEY"), "{err}");
}

#[test]
fn notify_targets_read_secrets_from_env_and_never_echo_them() {
    let notify = Config::parse(NOTIFY).unwrap().notify;
    let env = |slack: &'static str| {
        let vars = [("SLACK", slack), ("K", "k"), ("T", "t")];
        move |n: &str| vars.iter().find(|v| v.0 == n && !v.1.is_empty()).map(|v| v.1.to_owned())
    };
    assert_eq!(notify.targets(env("https://hooks.slack.com/s")).unwrap().len(), 3);
    let err = format!("{:#}", notify.targets(env("")).err().unwrap());
    assert!(err.contains("$SLACK"), "{err}");
    let err = format!("{:#}", notify.targets(env("http://hooks.slack.com/secret")).err().unwrap());
    assert!(err.contains("https://") && !err.contains("secret"), "{err}");
}

/// Userinfo in front of a loopback name must not pass as loopback, in any channel.
#[test]
fn notice_urls_with_userinfo_are_refused_on_every_channel() {
    let bad = [
        "http://localhost:18306@10.0.0.1:18306/hook",
        "http://user@localhost/hook",
        "http://user:pw@127.0.0.1/hook",
        "http://127.0.0.1@10.0.0.1/hook",
        "https://user:pw@hooks.slack.com/s",
        "http://10.0.0.1/hook",
        "http://localhost.evil.example/hook",
        "not a url",
    ];
    let slack = Config::parse("[notify]\nslack_webhook_env = \"S\"").unwrap().notify;
    for url in bad {
        let env = |_: &str| Some(url.to_owned());
        assert!(slack.targets(env).is_err(), "slack accepted {url}");
        let linear =
            format!("[notify.linear]\napi_key_env = \"K\"\nteam_id = \"t\"\nurl = {url:?}");
        let jira = format!(
            "[notify.jira]\nurl = {url:?}\nproject = \"P\"\nemail = \"e\"\ntoken_env = \"T\""
        );
        let cloud = format!("[sink]\nkind = \"cloud\"\ncloud_url = {url:?}");
        for text in [linear, jira, cloud] {
            assert!(Config::parse(&text).is_err(), "accepted {url} in {text}");
        }
    }
    let good = |_: &str| Some("http://localhost:18306/hook".to_owned());
    assert_eq!(slack.targets(good).unwrap().len(), 1);
}

#[test]
fn services_come_from_flags_or_system_toml_and_are_checked() {
    let base = std::path::Path::new("/w");
    let spec = parse_flag(base, "billing=../billing:uv run app.py").unwrap();
    let command = vec!["uv".to_owned(), "run".to_owned(), "app.py".to_owned()];
    assert_eq!(
        spec,
        ServiceSpec { name: "billing".into(), path: base.join("../billing"), command }
    );
    assert_eq!(parse_flag(base, "gw=.").unwrap().command, Vec::<String>::new());
    assert!(parse_flag(base, "no-equals-sign").is_err());
    for bad in [&["a=.", "a=b"][..], &["bad name=."], &[]] {
        let flags: Vec<String> = bad.iter().map(|f| (*f).to_owned()).collect();
        assert!(load(std::path::Path::new("/nonexistent-reproit-dir"), &flags).is_err(), "{bad:?}");
    }
    for bad in [
        "[trace]\nservice = \"has space\"",
        "[trace]\ninternal_hosts = [\"a,b\"]",
        "[notify]\ncooldown_secs = 604801",
        "[record]\ncooldown_secs = 604801",
        "[record]\ncooldown_secs = -1",
        "[record]\nignore_paths = [\"health\"]",
        "[record]\nignore_paths = [\"/a?b=1\"]",
        "[record]\nignore_paths = [\"/a#b\"]",
        "[record]\nignore_paths = [\"/a b\"]",
        "[store]\nmax_bytes = 1048575",
    ] {
        assert!(Config::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(Config::parse("").unwrap().store.max_bytes, 536_870_912);
    assert_eq!(Config::parse("[store]\nmax_bytes = 1048576").unwrap().store.max_bytes, 1 << 20);
    assert_eq!(Config::parse("").unwrap().record.cooldown_secs, 60);
    assert_eq!(Config::parse("[record]\ncooldown_secs = 0").unwrap().record.cooldown_secs, 0);
    let defaults = Config::parse("[record]\ncooldown_secs = 5").unwrap().record.ignore_paths;
    assert_eq!(defaults, ["/health", "/healthz", "/ready", "/readyz", "/livez", "/metrics"]);
    let custom = Config::parse("[record]\nignore_paths = [\"/ping\"]").unwrap();
    assert_eq!(custom.record.ignore_paths, ["/ping"]);
    let none = Config::parse("[record]\nignore_paths = []").unwrap().record.ignore_paths;
    assert_eq!(none, Vec::<String>::new());
    let long = format!("[record]\nignore_paths = [\"/{}\"]", "a".repeat(256));
    let many = format!("[record]\nignore_paths = {:?}", vec!["/a"; 65]);
    let edge = format!("[record]\nignore_paths = {:?}", vec!["/a"; 64]);
    assert!(Config::parse(&edge).is_ok());
    for bad in [long, many, "[record]\nignore_paths = [\"a\"]".to_owned()] {
        let err = Config::parse(&bad).unwrap_err().to_string();
        assert!(err.contains("[record] ignore_paths"), "{err}");
    }
    let ok = Config::parse("[trace]\nservice = \"gw\"\ninternal_hosts = [\"billing:8102\"]");
    assert_eq!(ok.unwrap().trace.internal_hosts, ["billing:8102"]);
}

#[test]
fn cloud_sink_config() {
    let cloud = Config::parse("[sink]\nkind = \"cloud\"").unwrap();
    assert_eq!(cloud.sink.kind, SinkKind::Cloud);
    assert_eq!(cloud.sink.cloud_url, "https://cloud.reproit.com");
    assert_eq!(cloud.sink.api_key_env, "REPROIT_API_KEY");
    let local =
        "[sink]\nkind = \"cloud\"\ncloud_url = \"http://127.0.0.1:8080\"\napi_key_env = \"K\"";
    assert_eq!(Config::parse(local).unwrap().sink.cloud_url, "http://127.0.0.1:8080");
    for (text, want) in [
        ("[sink]\nkind = \"cloud\"\nbucket = \"b\"", "need kind = \"s3\""),
        ("[sink]\ncloud_url = \"http://cloud.example\"", "cloud_url must start with https://"),
        ("[sink]\napi_key_env = \"A-B\"", "not an environment variable name"),
    ] {
        let err = format!("{:#}", Config::parse(text).unwrap_err());
        assert!(err.contains(want), "{text:?}: {err}");
    }
}

#[test]
fn authored_spec_builds_a_capture_and_refuses_bad_values() {
    use reproit_cli::create::{Spec, build};
    use reproit_record::{Body, CaptureId, Origin};
    let id = CaptureId::new(1_797_166_492_921, 1);
    let spec = |v: serde_json::Value| serde_json::from_value::<Spec>(v).unwrap();
    let good = spec(serde_json::json!({
        "request": {"method": "post", "path": "/pay", "headers": {"x-a": "1"}, "body": {"n": 1}},
        "calls": {"redis:get:0123456789ab": null, "mysql:select:0123456789ab": {"columns": []}},
        "clock": [1.5, 2.5], "auth_claims": {"sub": "42"}, "env": {"A": null}}));
    let capture = build(&good, id.clone(), 7, Some("shop".into())).unwrap();
    assert_eq!((capture.request.method.as_str(), capture.op_id.as_str()), ("POST", id.as_str()));
    assert_eq!(capture.request.body, Body::Text(r#"{"n":1}"#.into()));
    assert_eq!((capture.ticks.clock, capture.ticks.auth.len()), (vec![1.5, 2.5], 1));
    assert_eq!((capture.origin, capture.answers.len()), (Origin::Authored, 2));
    assert_eq!(capture.service.as_deref(), Some("shop"));
    for (bad, want) in [
        (serde_json::json!({"request": {"method": "GET", "path": "x"}}), "request.target"),
        (serde_json::json!({"request": {"method": "GET", "path": "/"}, "clock": "now"}), "clock"),
        (
            serde_json::json!({"request": {"method": "GET", "path": "/"},
                               "calls": {"http:get:0123456789ab": {"status": 99}}}),
            "answer.status",
        ),
    ] {
        let err = format!("{:#}", build(&spec(bad), id.clone(), 7, None).unwrap_err());
        assert!(err.contains(want), "{err}");
    }
}

/// The reply that `create` prints for a diverged call is a valid answer of the reply type that
/// the command returns, so it works as written: INCR gets an integer, not `{"status": "OK"}`.
#[test]
fn diverged_snippets_are_valid_answers_of_the_right_type() {
    use reproit_cli::create::snippet;
    use reproit_record::{Answer, CallKey, PgType, RedisValue};
    let redis = |verb: &str| {
        let key = CallKey::try_from(format!("redis:{verb}:0123456789ab")).unwrap();
        let value = snippet(&key, &serde_json::Value::Null);
        match Answer::parse(key.protocol(), &value) {
            Ok(Answer::Redis(reply)) => reply,
            other => panic!("{verb}: {value} gives {other:?}"),
        }
    };
    for verb in ["incr", "decr", "del", "exists", "expire", "ttl", "llen", "sadd", "hset"] {
        assert_eq!(redis(verb), RedisValue::Int(1), "{verb}");
    }
    assert_eq!(redis("get"), RedisValue::Bulk(b"value".to_vec()));
    assert_eq!(redis("lrange"), RedisValue::Array(vec![]));
    assert_eq!(redis("set"), RedisValue::Simple("OK".into()));
    let key = CallKey::try_from("pg:select:0123456789ab".to_owned()).unwrap();
    let rows = Answer::parse(key.protocol(), &snippet(&key, &serde_json::Value::Null)).unwrap();
    assert!(matches!(rows, Answer::Rows { types, .. } if types == [PgType::Int4]));
    // Parse and Bind of one statement are two steps, and the call line shows the SQL once.
    let step = |execute| reproit_record::PgStep { sql: "SELECT 1".into(), params: vec![], execute };
    let call = reproit_record::Call::Postgres { steps: vec![step(false), step(true)] };
    assert_eq!(reproit_cli::output::call_line(&call), "SELECT 1");
}

/// Kutt reads the host to find a custom domain. Replay once sent `127.0.0.1:<port>`, so the app
/// ran a query with another value and replay diverged.
#[test]
fn replay_request_keeps_the_recorded_host() {
    let op = OpId::try_from("op1".to_owned()).unwrap();
    let req = |headers: &[(&str, &str)]| HttpRequest {
        method: "POST".into(),
        target: "/api".into(),
        headers: headers.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect(),
        body: Body::Text("{}".into()),
    };
    let head = |r: &HttpRequest| String::from_utf8(encode(r, &op, 4000).unwrap()).unwrap();
    let kept = head(&req(&[("Host", "links.example.com"), ("accept", "*/*")]));
    assert!(kept.starts_with("POST /api HTTP/1.1\r\nhost: links.example.com\r\n"), "{kept}");
    assert_eq!(kept.matches("ost: ").count(), 1, "{kept}");
    for absent in [&[][..], &[("host", "")][..], &[("host", "a\r\nx: y")][..]] {
        let sent = head(&req(absent));
        assert!(sent.starts_with("POST /api HTTP/1.1\r\nhost: 127.0.0.1:4000\r\n"), "{sent}");
        assert!(!sent.contains("x: y"), "{sent}");
    }
}
