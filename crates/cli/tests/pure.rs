//! Tables for the pure parts: config, URLs, argument dispatch, and key resolution.

use std::net::SocketAddr;
use std::path::PathBuf;

use reproit_cli::appenv::{Addrs, EnvMode, app_env, replay_argv};
use reproit_cli::cli::{Command, Invocation, parse};
use reproit_cli::config::{CLOUD_URL, EnvNames, find_root};
use reproit_cli::key::key_hex;
use reproit_cli::request::encode;
use reproit_cli::system::{ServiceSpec, load, parse_flag};
use reproit_cli::urls::{DepUrl, parse_dep};
use reproit_record::{Body, HttpRequest, OpId, Protocol};

mod common;
use common::args;

const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

#[test]
fn replay_argv_sets_the_replay_port() {
    let table: &[(&[&str], &[&str])] = &[
        (&["uvicorn", "app:app", "--port", "8000"], &["uvicorn", "app:app", "--port", "9123"]),
        (&["x", "--port=8000", "-p", "80"], &["x", "--port=9123", "-p", "9123"]),
        (&["gunicorn", "-b", "0.0.0.0:8000"], &["gunicorn", "-b", "0.0.0.0:9123"]),
        (
            &["x", "--bind=[::1]:8000", "--bind", "unix:/s"],
            &["x", "--bind=[::1]:9123", "--bind", "unix:/s"],
        ),
        (
            &["dotnet", "run", "--urls", "http://h:5000/"],
            &["dotnet", "run", "--urls", "http://h:9123/"],
        ),
        (&["x", "--urls=http://h:5000"], &["x", "--urls=http://h:9123"]),
        (&["x", "--urls", "http://a:1;http://b:2"], &["x", "--urls", "http://a:1;http://b:2"]),
        (
            &["--port=$PORT", "${PORT}/x", "$PORTS", "$PORT_2"],
            &["--port=9123", "9123/x", "$PORTS", "$PORT_2"],
        ),
        (
            &["cargo", "run", "-p", "web", "--release", "8000"],
            &["cargo", "run", "-p", "web", "--release", "8000"],
        ),
        (&["node", "s.js", "--port"], &["node", "s.js", "--port"]),
    ];
    for (argv, want) in table {
        let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
        assert_eq!(replay_argv(&argv, "PORT", 9123), *want, "{argv:?}");
    }
}

/// Replay gives every running proxy a URL, also with none inherited, in each driver's format.
#[test]
fn replay_env_falls_back_to_a_url_per_dependency() {
    let addr = |port| Some(SocketAddr::from(([127, 0, 0, 1], port)));
    let (control, http) = (addr(1).unwrap(), addr(2).unwrap());
    let addrs = Addrs {
        control,
        http,
        postgres: addr(3),
        redis: addr(4),
        mysql: addr(5),
        mongodb: addr(6),
        nats: addr(7),
        amqp: addr(8),
        kafka: addr(10),
    };
    let all = Protocol::ALL;
    let mode = EnvMode::Replay { port_env: "PORT", port: 9, used: &all };
    let env = app_env(&mode, &addrs, &EnvNames::default(), &|_| None, None).unwrap();
    let url = |name: &str| env.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    assert_eq!(url("DATABASE_URL"), Some("postgres://reproit:reproit@127.0.0.1:3/reproit"));
    assert_eq!(url("REDIS_URL"), Some("redis://127.0.0.1:4"));
    assert_eq!(url("MYSQL_URL"), Some("mysql://reproit:reproit@127.0.0.1:5/reproit"));
    assert_eq!(url("MONGODB_URL"), Some("mongodb://127.0.0.1:6/reproit?directConnection=true"));
    assert_eq!(url("NATS_URL"), Some("nats://127.0.0.1:7"));
    assert_eq!(url("AMQP_URL"), Some("amqp://127.0.0.1:8"));
    assert_eq!(url("KAFKA_BROKERS"), Some("127.0.0.1:10"));
    let record = EnvMode::Record { no_proxy: "" };
    let env = app_env(&record, &addrs, &EnvNames::default(), &|_| None, None).unwrap();
    assert!(!env.iter().any(|(n, _)| n == "DATABASE_URL"), "{env:?}");
}

/// A replay gives the app no URL for a backend that the capture never used. Such an app may
/// switch the backend on when the variable is set, which record mode never did. An inherited
/// URL or an `[env]` name that the user chose still counts as explicit.
#[test]
fn replay_env_skips_backends_the_capture_did_not_use() {
    let addr = |port| Some(SocketAddr::from(([127, 0, 0, 1], port)));
    let addrs = Addrs {
        control: addr(1).unwrap(),
        http: addr(2).unwrap(),
        postgres: addr(3),
        redis: addr(4),
        mysql: addr(5),
        mongodb: addr(6),
        nats: addr(7),
        amqp: addr(8),
        kafka: addr(10),
    };
    let names = |env: &[(String, String)]| env.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    let mode = EnvMode::Replay { port_env: "PORT", port: 9, used: &[Protocol::Postgres] };
    let env = app_env(&mode, &addrs, &EnvNames::default(), &|_| None, None).unwrap();
    let set = names(&env);
    assert!(set.contains(&"DATABASE_URL".to_owned()), "{set:?}");
    for unused in ["REDIS_URL", "MYSQL_URL", "MONGODB_URL", "NATS_URL", "AMQP_URL", "KAFKA_BROKERS"]
    {
        assert!(!set.contains(&unused.to_owned()), "{unused}: {set:?}");
    }
    let inherited = |name: &str| (name == "REDIS_URL").then(|| "redis://cache:6379".to_owned());
    let env = app_env(&mode, &addrs, &EnvNames::default(), &inherited, None).unwrap();
    assert!(names(&env).contains(&"REDIS_URL".to_owned()), "an inherited URL stays");
    let custom = EnvNames { mysql: "DB_DSN".into(), ..EnvNames::default() };
    let env = app_env(&mode, &addrs, &custom, &|_| None, None).unwrap();
    assert!(names(&env).contains(&"DB_DSN".to_owned()), "a configured name stays");
    let custom = EnvNames { amqp: "RABBITMQ_URL".into(), ..EnvNames::default() };
    let env = app_env(&mode, &addrs, &custom, &|_| None, None).unwrap();
    assert!(names(&env).contains(&"RABBITMQ_URL".to_owned()), "a configured broker name stays");
}

/// Broker values: NATS and AMQP URLs keep their login, `amqps://` asks the proxy for TLS, and
/// Kafka takes one bare bootstrap `host:port`.
#[test]
fn broker_urls_point_at_the_proxy() {
    let proxy: SocketAddr = "127.0.0.1:7416".parse().unwrap();
    let table: &[(Protocol, &str, &str, bool, &str)] = &[
        (Protocol::Nats, "nats://u:p@bus:4333", "bus:4333", false, "nats://u:p@127.0.0.1:7416"),
        (Protocol::Nats, "nats://bus", "bus:4222", false, "nats://127.0.0.1:7416"),
        (Protocol::Amqp, "amqp://g:g@mq/vh", "mq:5672", false, "amqp://g:g@127.0.0.1:7416/vh"),
        (Protocol::Amqp, "amqps://g:g@mq/vh", "mq:5671", true, "amqp://g:g@127.0.0.1:7416/vh"),
        (Protocol::Kafka, "kafka1:19092", "kafka1:19092", false, "127.0.0.1:7416"),
        (Protocol::Kafka, "kafka1", "kafka1:9092", false, "127.0.0.1:7416"),
    ];
    for (protocol, value, upstream, tls, app) in table {
        let parsed = parse_dep(*protocol, value).unwrap_or_else(|err| panic!("{value}: {err:#}"));
        assert_eq!(parsed.upstream(), *upstream, "{value}");
        assert_eq!(parsed.wants_tls(), *tls, "{value}");
        assert_eq!(parsed.app_url(proxy), *app, "{value}");
    }
    for bad in ["a:9092,b:9092", "kafka1:0", "kafka1:x"] {
        assert!(parse_dep(Protocol::Kafka, bad).is_err(), "{bad}");
    }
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

fn check_json() -> Command {
    let (report, diff, markdown, from_cloud) = (false, false, false, false);
    let (services, values, answer) = (vec![], vec![], vec![]);
    let (limit, jobs) = (None, 1);
    Command::Check {
        json: true,
        report,
        diff,
        markdown,
        services,
        values,
        answer,
        from_cloud,
        limit,
        jobs,
    }
}

#[test]
fn check_bounds_limit_and_jobs() {
    let check = |list: &[&str]| parse(&args(&[&["check"][..], list].concat()));
    let Ok(Invocation::Command(Command::Check { from_cloud, limit, jobs, answer, .. })) =
        check(&["--from-cloud", "--limit", "200", "--jobs", "16", "--answer", "k", "a.json"])
    else {
        panic!("check flags")
    };
    assert_eq!((from_cloud, limit, jobs, answer.len()), (true, Some(200), 16, 2));
    for bad in [
        &["--limit", "5"][..],
        &["--from-cloud", "--limit", "0"],
        &["--from-cloud", "--limit", "201"],
        &["--jobs", "0"],
        &["--jobs", "17"],
    ] {
        assert!(check(bad).is_err(), "{bad:?}");
    }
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
        Invocation::Replay { id: got, answers, json, .. } => {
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
        (&["check", "--json"], check_json()),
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
                values: vec![],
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
    // The colon of a Windows drive is part of the path, not the command separator.
    #[cfg(windows)]
    assert_eq!(
        parse_flag(base, r"a=C:\w\a:node s.js").unwrap(),
        ServiceSpec {
            name: "a".into(),
            path: base.join(r"C:\w\a"),
            command: vec!["node".into(), "s.js".into()]
        }
    );
    for bad in [&["a=.", "a=b"][..], &["bad name=."], &[]] {
        let flags: Vec<String> = bad.iter().map(|f| (*f).to_owned()).collect();
        assert!(load(std::path::Path::new("/nonexistent-reproit-dir"), &flags).is_err(), "{bad:?}");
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
