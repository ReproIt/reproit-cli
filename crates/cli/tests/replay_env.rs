//! The environment that replay gives the app: which backend variables, and with which URL.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use reproit_cli::appenv::{Addrs, AppEnv, EnvMode, app_env, backend_env};
use reproit_cli::config::EnvNames;
use reproit_record::Protocol;

fn replay<'a>(
    used: &'a [Protocol],
    recorded: Option<&'a BTreeMap<String, String>>,
    mongo_db: Option<&'a str>,
) -> EnvMode<'a> {
    EnvMode::Replay { port_env: "PORT", port: 9, used, recorded, mongo_db, exported: false }
}

fn addrs() -> Addrs {
    let addr = |port| Some(SocketAddr::from(([127, 0, 0, 1], port)));
    Addrs {
        control: addr(1).unwrap(),
        http: addr(2).unwrap(),
        postgres: addr(3),
        redis: addr(4),
        mysql: addr(5),
        mssql: addr(11),
        mongodb: addr(6),
        nats: addr(7),
        amqp: addr(8),
        kafka: addr(10),
    }
}

fn get<'a>(env: &'a AppEnv, name: &str) -> Option<&'a str> {
    env.set.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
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
        mssql: addr(11),
        mongodb: addr(6),
        nats: addr(7),
        amqp: addr(8),
        kafka: addr(10),
    };
    let all = Protocol::ALL;
    let mode = replay(&all, None, None);
    let env = app_env(&mode, &addrs, &EnvNames::default(), &|_| None, None).unwrap();
    let url = |name: &str| env.set.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    assert_eq!(url("DATABASE_URL"), Some("postgresql://reproit:reproit@127.0.0.1:3/reproit"));
    assert_eq!(url("REDIS_URL"), Some("redis://127.0.0.1:4"));
    assert_eq!(url("MYSQL_URL"), Some("mysql://reproit:reproit@127.0.0.1:5/reproit"));
    let mssql = "Server=127.0.0.1,11;Database=reproit;User Id=reproit;Password=reproit;\
        Encrypt=False;TrustServerCertificate=True";
    assert_eq!(url("MSSQL_URL"), Some(mssql));
    assert_eq!(url("MONGODB_URL"), Some("mongodb://127.0.0.1:6/reproit?directConnection=true"));
    assert_eq!(url("NATS_URL"), Some("nats://127.0.0.1:7"));
    assert_eq!(url("AMQP_URL"), Some("amqp://127.0.0.1:8"));
    assert_eq!(url("KAFKA_BROKERS"), Some("127.0.0.1:10"));
    let record = EnvMode::Record { no_proxy: "" };
    let env = app_env(&record, &addrs, &EnvNames::default(), &|_| None, None).unwrap();
    assert!(!env.set.iter().any(|(n, _)| n == "DATABASE_URL"), "{env:?}");
}

/// A replay gives the app no URL for a backend that the capture never used. Such an app may
/// switch the backend on when the variable is set, which record mode never did. An `[env]` name
/// that the user chose still counts as explicit. A URL in the shell of `reproit` does not,
/// or a `REDIS_URL` there makes a Mongo-only app fail on the replay Redis.
#[test]
fn replay_env_skips_backends_the_capture_did_not_use() {
    let addr = |port| Some(SocketAddr::from(([127, 0, 0, 1], port)));
    let addrs = Addrs {
        control: addr(1).unwrap(),
        http: addr(2).unwrap(),
        postgres: addr(3),
        redis: addr(4),
        mysql: addr(5),
        mssql: addr(11),
        mongodb: addr(6),
        nats: addr(7),
        amqp: addr(8),
        kafka: addr(10),
    };
    let names = |env: &AppEnv| env.set.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    let mode = replay(&[Protocol::Postgres], None, None);
    let env = app_env(&mode, &addrs, &EnvNames::default(), &|_| None, None).unwrap();
    let set = names(&env);
    assert!(set.contains(&"DATABASE_URL".to_owned()), "{set:?}");
    for unused in ["REDIS_URL", "MYSQL_URL", "MONGODB_URL", "NATS_URL", "AMQP_URL", "KAFKA_BROKERS"]
    {
        assert!(!set.contains(&unused.to_owned()), "{unused}: {set:?}");
    }
    let inherited = |name: &str| (name == "REDIS_URL").then(|| "redis://cache:6379".to_owned());
    let env = app_env(&mode, &addrs, &EnvNames::default(), &inherited, None).unwrap();
    assert!(!names(&env).contains(&"REDIS_URL".to_owned()), "an unused shell URL is removed");
    assert_eq!(env.unset, ["REDIS_URL"]);
    let custom = EnvNames { mysql: "DB_DSN".into(), ..EnvNames::default() };
    let env = app_env(&mode, &addrs, &custom, &|_| None, None).unwrap();
    assert!(names(&env).contains(&"DB_DSN".to_owned()), "a configured name stays");
    let custom = EnvNames { amqp: "RABBITMQ_URL".into(), ..EnvNames::default() };
    let env = app_env(&mode, &addrs, &custom, &|_| None, None).unwrap();
    assert!(names(&env).contains(&"RABBITMQ_URL".to_owned()), "a configured broker name stays");
}

/// `SQLAlchemy` 2 refuses `postgres://`, so a replay keeps the recorded scheme, and with no
/// recorded scheme it uses `postgresql://`. The recorded database name stays too.
#[test]
fn replay_keeps_the_recorded_postgres_scheme_and_database() {
    let used = [Protocol::Postgres];
    let env = app_env(&replay(&used, None, None), &addrs(), &EnvNames::default(), &|_| None, None);
    let want = "postgresql://reproit:reproit@127.0.0.1:3/reproit";
    assert_eq!(get(&env.unwrap(), "DATABASE_URL"), Some(want));
    let recorded = BTreeMap::from([("DATABASE_URL".to_owned(), "postgres:///shop".to_owned())]);
    let mode = replay(&used, Some(&recorded), None);
    let env = app_env(&mode, &addrs(), &EnvNames::default(), &|_| None, None).unwrap();
    let want = "postgres://reproit:reproit@127.0.0.1:3/shop";
    assert_eq!(get(&env, "DATABASE_URL"), Some(want));
    // An inherited URL keeps its login, but the scheme and database follow the record.
    let inherited = |_: &str| Some("postgresql://u:p@db:5432/other?sslmode=disable".to_owned());
    let env = app_env(&mode, &addrs(), &EnvNames::default(), &inherited, None).unwrap();
    let want = "postgres://u:p@127.0.0.1:3/shop?sslmode=disable";
    assert_eq!(get(&env, "DATABASE_URL"), Some(want));
}

/// A replay on another database diverges on `findAndModify`. With no `backend_env`, the
/// database of the capture's calls applies.
#[test]
fn replay_keeps_the_recorded_mongo_database() {
    let (used, names) = ([Protocol::Mongo], EnvNames::default());
    let recorded = BTreeMap::from([("MONGODB_URL".to_owned(), "mongodb:///aobtest".to_owned())]);
    let env = app_env(&replay(&used, Some(&recorded), None), &addrs(), &names, &|_| None, None);
    let want = "mongodb://127.0.0.1:6/aobtest?directConnection=true";
    assert_eq!(get(&env.unwrap(), "MONGODB_URL"), Some(want));
    let env = app_env(&replay(&used, None, Some("shop")), &addrs(), &names, &|_| None, None);
    let want = "mongodb://127.0.0.1:6/shop?directConnection=true";
    assert_eq!(get(&env.unwrap(), "MONGODB_URL"), Some(want));
}

/// A `REDIS_URL` in the shell of `reproit` must not reach a replay of an app that recorded no
/// Redis, or the app fails on the replay Redis. A capture that says which variables the app
/// got replays with only those, and the shell value is removed.
#[test]
fn replay_gives_only_the_recorded_backend_variables() {
    let used = [Protocol::Mongo];
    let names = EnvNames { mongodb: "DATABASE_URI".into(), ..EnvNames::default() };
    let recorded = BTreeMap::from([("DATABASE_URI".to_owned(), "mongodb:///reproit".to_owned())]);
    let inherited = |name: &str| (name == "REDIS_URL").then(|| "redis://cache:6379".to_owned());
    let mode = replay(&used, Some(&recorded), None);
    let env = app_env(&mode, &addrs(), &names, &inherited, None).unwrap();
    assert_eq!(get(&env, "REDIS_URL"), None, "{env:?}");
    assert_eq!(env.unset, ["REDIS_URL"]);
    assert!(get(&env, "DATABASE_URI").is_some());
    // A variable the recorded app got stays, even with no recorded call.
    let recorded = BTreeMap::from([("REDIS_URL".to_owned(), "redis:///".to_owned())]);
    let env = app_env(&replay(&used, Some(&recorded), None), &addrs(), &names, &inherited, None);
    assert_eq!(get(&env.unwrap(), "REDIS_URL"), Some("redis://127.0.0.1:4"));
}

/// Record keeps each backend variable as a scheme and a path, never the login or host.
#[test]
fn record_keeps_backend_shapes_without_logins() {
    let values = |name: &str| match name {
        "DATABASE_URL" => Some("postgres://u:secret@db:5432/shop?sslmode=require".to_owned()),
        "MONGODB_URL" => Some("mongodb://u:p@m/orders?authSource=admin".to_owned()),
        "KAFKA_BROKERS" => Some("kafka:9092".to_owned()),
        _ => None,
    };
    let shapes = backend_env(&addrs(), &EnvNames::default(), &values).unwrap();
    let want = [
        ("DATABASE_URL", "postgres:///shop"),
        ("KAFKA_BROKERS", ""),
        ("MONGODB_URL", "mongodb:///orders"),
    ];
    let want: BTreeMap<String, String> =
        want.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    assert_eq!(shapes, want);
}

/// SQL Server: record keeps only the database of an ADO.NET string, and replay sets it back.
#[test]
fn replay_keeps_the_recorded_sql_server_database() {
    let value = "Server=tcp:db.internal,1433;Database=shop;User Id=sa;Password=Secret1!";
    let shapes = backend_env(&addrs(), &EnvNames::default(), &|name: &str| {
        (name == "MSSQL_URL").then(|| value.to_owned())
    });
    let shapes = shapes.unwrap();
    assert_eq!(shapes.get("MSSQL_URL").map(String::as_str), Some("mssql:///shop"));
    let used = [Protocol::Mssql];
    let env = app_env(
        &replay(&used, Some(&shapes), None),
        &addrs(),
        &EnvNames::default(),
        &|_| None,
        None,
    );
    let got = get(&env.unwrap(), "MSSQL_URL").unwrap().to_owned();
    assert!(got.contains("Database=shop") && got.contains("127.0.0.1,11"), "{got}");
    assert!(!got.contains("Secret1!"), "{got}");
}

/// An exported file names no variable of the recorded app, which may need one to start. So each
/// server that the shell names gets a proxy with no calls, in the form of the shell value. A
/// variable that is set nowhere is not made up, and a local file stays as it is.
#[test]
fn replay_of_an_exported_file_points_each_shell_backend_at_a_proxy() {
    let exported = EnvMode::Replay {
        port_env: "PORT",
        port: 9,
        used: &[Protocol::Http],
        recorded: None,
        mongo_db: None,
        exported: true,
    };
    let mssql = "Server=db.live,1433;Database=shop;User Id=u;Password=p";
    let shell = [
        ("DATABASE_URL", "postgres://u:p@db.live:5432/shop", "postgres://u:p@127.0.0.1:3/shop"),
        ("REDIS_URL", "rediss://cache.live:6380/2", "redis://127.0.0.1:4/2"),
        ("MYSQL_URL", "mysql://u:p@my.live/shop", "mysql://u:p@127.0.0.1:5/shop"),
        ("MSSQL_URL", mssql, "Database=shop"),
        ("MONGODB_URL", "mongodb://u:p@m.live/shop", "mongodb://127.0.0.1:6/shop"),
        ("NATS_URL", "nats://n.live:4222", "nats://127.0.0.1:7"),
        ("AMQP_URL", "amqps://r.live/v", "amqp://127.0.0.1:8/v"),
        ("KAFKA_BROKERS", "k1.live:9092,k2.live:9092", "127.0.0.1:10"),
    ];
    let inherited = |name: &str| {
        shell.iter().find(|(n, ..)| *n == name).map(|(_, value, _)| (*value).to_owned())
    };
    let env = app_env(&exported, &addrs(), &EnvNames::default(), &inherited, None).unwrap();
    for (name, _, want) in shell {
        let got = get(&env, name).unwrap_or_else(|| panic!("{name}: {env:?}"));
        assert!(got.contains(want) && !got.contains(".live"), "{name}: {got}");
    }
    assert!(env.unset.is_empty(), "{env:?}");
    let env = app_env(&exported, &addrs(), &EnvNames::default(), &|_| None, None).unwrap();
    for (name, ..) in shell {
        assert_eq!(get(&env, name), None, "{name} is made up");
    }
    for local in ["", "sqlite:///x.db", "file:./x.db", "memory:"] {
        let value = |name: &str| (name == "DATABASE_URL").then(|| local.to_owned());
        let env = app_env(&exported, &addrs(), &EnvNames::default(), &value, None).unwrap();
        assert_eq!((get(&env, "DATABASE_URL"), env.unset.len()), (None, 0), "{local:?}");
    }
}
