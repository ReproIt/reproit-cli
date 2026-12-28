//! JDBC URLs, as Java and Spring apps hold them: what record takes from one, what the app gets,
//! and what replay gives in a shell that has no value.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;

use reproit_cli::appenv::{Addrs, AppEnv, EnvMode, app_env, cover_recorded};
use reproit_cli::config::EnvNames;
use reproit_cli::urls::{DepUrl, parse_dep};
use reproit_record::Protocol::{self, Mssql, Mysql, Postgres};

const SPRING: &str = "SPRING_DATASOURCE_URL";

fn proxy() -> SocketAddr {
    "127.0.0.1:7419".parse().unwrap()
}

fn dep(protocol: Protocol, value: &str) -> DepUrl {
    parse_dep(protocol, value).unwrap_or_else(|err| panic!("{value}: {err:#}"))
}

fn addrs() -> Addrs {
    let at = |port| Some(SocketAddr::from(([127, 0, 0, 1], port)));
    Addrs {
        control: proxy(),
        http: proxy(),
        postgres: at(7419),
        redis: None,
        mysql: at(7419),
        mssql: at(7419),
        mongodb: None,
        nats: None,
        amqp: None,
        kafka: None,
    }
}

/// The variable that the app gets when `[env]` names `SPRING_DATASOURCE_URL` for `protocol`.
fn given(protocol: Protocol, mode: &EnvMode, value: Option<&str>) -> Option<String> {
    let mut names = EnvNames::default();
    let name = match protocol {
        Postgres => &mut names.database,
        Mysql => &mut names.mysql,
        _ => &mut names.mssql,
    };
    SPRING.clone_into(name);
    let addrs = addrs();
    let shell: HashMap<_, _> = value.map(|v| (SPRING, v.to_owned())).into_iter().collect();
    let env = app_env(mode, &addrs, &names, &|n| shell.get(n).cloned(), None).unwrap();
    env.set.into_iter().find(|(n, _)| n == SPRING).map(|(_, v)| v)
}

fn replayed(protocol: Protocol, shape: &str, value: Option<&str>) -> String {
    let recorded = BTreeMap::from([(SPRING.to_owned(), shape.to_owned())]);
    let mode = EnvMode::Replay {
        port_env: "PORT",
        port: 8000,
        used: &[protocol],
        recorded: Some(&recorded),
        mongo_db: None,
        exported: false,
    };
    given(protocol, &mode, value).expect("replay gives the variable")
}

/// Each row: the protocol, the value at record time, the server, the URL of the app in record
/// mode, the shape, and the URL of a replay in a clean shell.
#[test]
fn a_jdbc_url_is_recorded_and_replayed_in_its_own_form() {
    let table = [
        (
            Postgres,
            "jdbc:postgresql://db.live/shop?user=app&password=s3cret",
            "db.live:5432",
            "jdbc:postgresql://127.0.0.1:7419/shop?user=app&password=s3cret",
            "jdbc:postgresql:///shop",
            "jdbc:postgresql://127.0.0.1:7419/shop",
        ),
        (
            Postgres,
            "jdbc:postgresql://db.live:6000/shop?sslmode=require",
            "db.live:6000",
            "jdbc:postgresql://127.0.0.1:7419/shop?sslmode=disable",
            "jdbc:postgresql:///shop",
            "jdbc:postgresql://127.0.0.1:7419/shop",
        ),
        (
            Mysql,
            "jdbc:mysql://db.live/shop?sslMode=REQUIRED",
            "db.live:3306",
            "jdbc:mysql://127.0.0.1:7419/shop?sslMode=DISABLED",
            "jdbc:mysql:///shop",
            "jdbc:mysql://127.0.0.1:7419/shop",
        ),
        (
            Mysql,
            "jdbc:mariadb://db.live:3307/shop?sslMode=verify-full&user=app",
            "db.live:3307",
            "jdbc:mariadb://127.0.0.1:7419/shop?sslMode=disable&user=app",
            "jdbc:mariadb:///shop",
            "jdbc:mariadb://127.0.0.1:7419/shop",
        ),
        (
            Mssql,
            "jdbc:sqlserver://db.live:1444;databaseName=shop;user=sa;password={s3;cret}",
            "db.live:1444",
            "jdbc:sqlserver://127.0.0.1:7419;databaseName=shop;user=sa;password={s3;cret};\
             encrypt=false",
            "jdbc:sqlserver:///shop",
            "jdbc:sqlserver://127.0.0.1:7419;databaseName=shop;encrypt=false",
        ),
        (
            Mssql,
            "jdbc:sqlserver://db.live;encrypt=true;trustServerCertificate=true;",
            "db.live:1433",
            "jdbc:sqlserver://127.0.0.1:7419;encrypt=False;trustServerCertificate=true;",
            "jdbc:sqlserver:///",
            "jdbc:sqlserver://127.0.0.1:7419;encrypt=false",
        ),
    ];
    for (protocol, value, server, app, shape, replay) in table {
        let url = dep(protocol, value);
        assert_eq!(url.upstream(), server, "{value}");
        assert_eq!(url.shape(), shape, "{value}");
        let record = EnvMode::Record { no_proxy: "" };
        assert_eq!(given(protocol, &record, Some(value)).as_deref(), Some(app), "{value}");
        assert_eq!(replayed(protocol, shape, None), replay, "{value}");
    }
}

#[test]
fn the_shell_of_a_replay_can_hold_another_form() {
    let pg = replayed(Postgres, "jdbc:postgresql:///shop", Some("postgres://u:p@other/x"));
    assert_eq!(pg, "jdbc:postgresql://127.0.0.1:7419/shop");
    let ado = Some("Server=other;Database=x;Password=s3cret");
    assert_eq!(
        replayed(Mssql, "jdbc:sqlserver:///shop", ado),
        "jdbc:sqlserver://127.0.0.1:7419;databaseName=shop;encrypt=false"
    );
    assert_eq!(
        replayed(Mssql, "mssql:///shop", Some("jdbc:sqlserver://other;databaseName=x")),
        "jdbc:sqlserver://127.0.0.1:7419;databaseName=shop;encrypt=false"
    );
    // A database name of a capture must not add a property, such as a server.
    assert_eq!(
        replayed(Mssql, "jdbc:sqlserver:///a;serverName=live", None),
        "jdbc:sqlserver://127.0.0.1:7419;encrypt=false"
    );
}

#[test]
fn tls_of_the_java_drivers() {
    for (protocol, value, wants) in [
        (Postgres, "jdbc:postgresql://h/d?ssl=true", true),
        (Postgres, "jdbc:postgresql://h/d", false),
        (Mysql, "jdbc:mysql://h/d?useSSL=true", false),
        (Mysql, "jdbc:mysql://h/d?useSSL=true&requireSSL=true", true),
        (Mysql, "jdbc:mysql://h/d?sslMode=VERIFY_CA", true),
        (Mysql, "jdbc:mariadb://h/d?sslMode=trust", true),
        (Mysql, "jdbc:mariadb://h/d?sslMode=disable", false),
        (Mssql, "jdbc:sqlserver://h;encrypt=strict", true),
        (Mssql, "jdbc:sqlserver://h;encrypt=false", false),
        (Mssql, "jdbc:sqlserver://h", false),
    ] {
        assert_eq!(dep(protocol, value).wants_tls(), wants, "{value}");
    }
    let preferred = dep(Mysql, "jdbc:mysql://h/d?useSSL=true").app_url(proxy());
    assert_eq!(preferred, "jdbc:mysql://127.0.0.1:7419/d?useSSL=false");
}

#[test]
fn a_jdbc_url_that_the_proxy_cannot_take_is_refused_with_no_value_in_the_error() {
    for value in [
        "jdbc:sqlserver://",
        "jdbc:sqlserver://;serverName=db;password=s3cret",
        "jdbc:sqlserver://db\\s3cret;databaseName=x",
        "jdbc:sqlserver://db;serverName=live;password=s3cret",
        "jdbc:sqlserver://db;instanceName=s3cret",
        "jdbc:sqlserver://db;failoverPartner=s3cret",
        "jdbc:sqlserver://db;password={s3cret",
        "jdbc:sqlserver://db;password={x}s3cret",
        "jdbc:sqlserver://db:s3cret",
    ] {
        let err = format!("{:#}", parse_dep(Mssql, value).expect_err(value));
        assert!(!err.contains("s3cret"), "{value}: {err}");
    }
    for value in ["jdbc:postgresql://a:1,b:2/d", "jdbc:postgresql:d", "jdbc:postgresql:///d"] {
        assert!(parse_dep(Postgres, value).is_err(), "{value}");
    }
}

/// The line of `[env]` can go after the record. The app must still not get the real server.
#[test]
fn a_recorded_jdbc_variable_that_env_no_longer_names_stays_offline() {
    for (shape, value, want) in [
        (
            "jdbc:postgresql:///shop",
            "jdbc:postgresql://db.live/shop",
            "jdbc:postgresql://127.0.0.1:7419/shop",
        ),
        ("jdbc:mysql:///shop", "jdbc:mysql://db.live/shop", "jdbc:mysql://127.0.0.1:7419/shop"),
        (
            "jdbc:mariadb:///shop",
            "jdbc:mariadb://db.live/shop",
            "jdbc:mariadb://127.0.0.1:7419/shop",
        ),
        (
            "jdbc:sqlserver:///shop",
            "jdbc:sqlserver://db.live;databaseName=shop",
            "jdbc:sqlserver://127.0.0.1:7419;databaseName=shop;encrypt=false",
        ),
    ] {
        let recorded = BTreeMap::from([(SPRING.to_owned(), shape.to_owned())]);
        let mode = EnvMode::Replay {
            port_env: "PORT",
            port: 8000,
            used: &[],
            recorded: Some(&recorded),
            mongo_db: None,
            exported: false,
        };
        let shell = |name: &str| (name == SPRING).then(|| value.to_owned());
        let mut env = AppEnv { set: Vec::new(), unset: Vec::new() };
        let names = EnvNames::default();
        let set = cover_recorded(&mut env, &mode, (&addrs(), &names), &[], &shell);
        assert_eq!(set.unwrap(), [SPRING], "{shape}");
        assert_eq!(env.set, [(SPRING.to_owned(), want.to_owned())], "{shape}");
    }
}
