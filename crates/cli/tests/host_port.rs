//! Host and port variables: which server each pair names, what record takes from it, and what
//! replay gives the app.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;

use reproit_cli::appenv::{Addrs, AppEnv, EnvMode, app_env};
use reproit_cli::config::{Config, EnvNames};
use reproit_cli::pairs::{self, Pair, Replayed, Server};
use reproit_record::Protocol::{self, Mysql, Postgres, Redis};

type Vars = HashMap<String, String>;

fn vars(list: &[(&str, &str)]) -> Vars {
    list.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
}

fn found(names: &EnvNames, list: &[(&str, &str)]) -> Vec<Pair> {
    let vars = vars(list);
    pairs::find(names, &|name| vars.get(name).cloned())
}

/// The protocol, host, and port of the only pair in `list`.
fn one(list: &[(&str, &str)]) -> (Option<Protocol>, String, u16) {
    let mut pairs = found(&EnvNames::default(), list);
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    let pair = pairs.remove(0);
    let Server::At { host, port } = pair.server else { panic!("{pair:?}") };
    (pair.protocol, host, port)
}

fn at(protocol: Protocol, host: &str, port: u16) -> (Option<Protocol>, String, u16) {
    (Some(protocol), host.to_owned(), port)
}

#[test]
fn each_known_pair_names_its_server() {
    for (host, port, protocol) in [
        ("PGHOST", "PGPORT", Postgres),
        ("POSTGRES_HOST", "POSTGRES_PORT", Postgres),
        ("DB_POSTGRESDB_HOST", "DB_POSTGRESDB_PORT", Postgres),
        ("PAPERLESS_DBHOST", "PAPERLESS_DBPORT", Postgres),
        ("MYSQL_HOST", "MYSQL_PORT", Mysql),
        ("REDIS_HOST", "REDIS_PORT", Redis),
    ] {
        assert_eq!(one(&[(host, "db.live"), (port, "7000")]), at(protocol, "db.live", 7000));
        let default = match protocol {
            Mysql => 3306,
            Redis => 6379,
            _ => 5432,
        };
        assert_eq!(one(&[(host, "db.live")]), at(protocol, "db.live", default), "{host}");
        assert!(found(&EnvNames::default(), &[(port, "7000")]).is_empty(), "{port} alone");
        assert!(found(&EnvNames::default(), &[(host, "")]).is_empty(), "empty {host}");
    }
    let paperless = |engine| {
        let list = [("PAPERLESS_DBHOST", "h"), ("PAPERLESS_DBENGINE", engine)];
        found(&EnvNames::default(), &list).first().map(|pair| pair.protocol)
    };
    assert_eq!(paperless("mariadb"), Some(Some(Mysql)));
    assert_eq!(paperless("postgresql"), Some(Some(Postgres)));
    assert_eq!(paperless("sqlite"), None);
}

#[test]
fn a_generic_pair_takes_its_type_from_evidence() {
    for prefix in ["DB_", "DATABASE_"] {
        let (host, port) = (format!("{prefix}HOST"), format!("{prefix}PORT"));
        let (host, port) = (host.as_str(), port.as_str());
        for (end, value, protocol) in [
            ("CONNECTION", "pgsql", Postgres),
            ("TYPE", "postgresdb", Postgres),
            ("CLIENT", "pg", Postgres),
            ("ENGINE", "django.db.backends.mysql", Mysql),
            ("DRIVER", "mariadb", Mysql),
        ] {
            let kind = format!("{prefix}{end}");
            let got = one(&[(host, "h"), (port, "7000"), (&kind, value)]);
            assert_eq!(got, at(protocol, "h", 7000), "{kind}");
        }
        assert_eq!(one(&[(host, "h"), (port, "5432")]), at(Postgres, "h", 5432));
        assert_eq!(one(&[(host, "h"), (port, "3306")]), at(Mysql, "h", 3306));
        assert_eq!(one(&[(host, "h:3306")]), at(Mysql, "h", 3306));
        let url = [(host, "h"), (port, "7000"), ("DATABASE_URL", "postgres://u@h:7000/x")];
        assert_eq!(one(&url), at(Postgres, "h", 7000));
        let url = [(host, "h"), (port, "7000"), ("MYSQL_URL", "mysql://u@h:7000/x")];
        assert_eq!(one(&url), at(Mysql, "h", 7000));
        let kind = format!("{prefix}CONNECTION");
        let other = format!("{prefix}CLIENT");
        for unclear in [
            vec![(host, "h")],
            vec![(host, "h"), (port, "7000")],
            vec![(host, "h"), (port, "7000"), ("DATABASE_URL", "postgres://u@other:7000/x")],
            vec![(host, "h"), (port, "5432"), (kind.as_str(), "sqlsrv")],
            vec![(host, "h"), (kind.as_str(), "mysql"), (other.as_str(), "pg")],
        ] {
            let pair = found(&EnvNames::default(), &unclear).remove(0);
            assert_eq!(pair.protocol, None, "{unclear:?}");
            let said = pair.unclear();
            assert!(said.contains(&format!("database = \"{host}:{port}\"")), "{said}");
        }
    }
}

#[test]
fn host_forms_that_libpq_and_apps_use() {
    assert_eq!(one(&[("PGHOST", "::1")]), at(Postgres, "::1", 5432));
    assert_eq!(one(&[("PGHOST", "[::1]")]), at(Postgres, "::1", 5432));
    assert_eq!(one(&[("REDIS_HOST", "[fd00::2]:7000")]), at(Redis, "fd00::2", 7000));
    assert_eq!(one(&[("DB_HOST", "h:5432"), ("DB_PORT", "5432")]), at(Postgres, "h", 5432));
    // libpq connects to the address and checks the certificate against the name.
    let hostaddr = [("PGHOST", "db.live"), ("PGHOSTADDR", "10.0.0.7")];
    assert_eq!(one(&hostaddr), at(Postgres, "10.0.0.7", 5432));
    let vars = vars(&hostaddr);
    let get = |name: &str| vars.get(name).cloned();
    let pair = pairs::find(&EnvNames::default(), &get).remove(0);
    assert_eq!(pair.url(&get).unwrap().unwrap(), "postgresql://db.live:5432");
    assert_eq!(pair.upstream().unwrap(), "10.0.0.7:5432");
    for bad in [
        vec![("PGHOST", "/var/run/postgresql")],
        vec![("PGHOST", "@abstract")],
        vec![("PGHOST", "a,b")],
        vec![("REDIS_HOST", "redis://h:6379")],
        vec![("DB_HOST", "h:5432"), ("DB_PORT", "5433")],
        vec![("MYSQL_HOST", "h"), ("MYSQL_PORT", "tcp://10.0.0.1:3306")],
        vec![("MYSQL_HOST", "h"), ("MYSQL_PORT", "0")],
    ] {
        let pair = found(&EnvNames::default(), &bad).remove(0);
        assert!(matches!(pair.server, Server::Unusable(_)), "{bad:?}: {pair:?}");
    }
}

#[test]
fn env_takes_a_pair_of_other_names() {
    let text = "[env]\ndatabase = \"APP_DB_HOST:APP_DB_PORT\"\nredis = \"CACHE\"\n";
    let env = Config::parse(text).unwrap().env;
    assert_eq!((env.database.as_str(), env.redis.as_str()), ("DATABASE_URL", "CACHE"));
    let pair = found(&env, &[("APP_DB_HOST", "h")]).remove(0);
    assert!(pair.configured);
    assert_eq!((pair.protocol, pair.port_var.as_str()), (Some(Postgres), "APP_DB_PORT"));
    // `[env]` also settles the type of a generic pair.
    let env = Config::parse("[env]\nmysql = \"DB_HOST:DB_PORT\"\n").unwrap().env;
    let pairs = found(&env, &[("DB_HOST", "h"), ("DB_PORT", "5432")]);
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    assert_eq!(pairs[0].protocol, Some(Mysql));
    for bad in ["database = \"A:\"", "database = \"A:A\"", "database = \"A:B:C\"", "nats = \"A:B\""]
    {
        assert!(Config::parse(&format!("[env]\n{bad}\n")).is_err(), "{bad}");
    }
}

fn record(names: &EnvNames, list: &[(&str, &str)]) -> pairs::Recording {
    let vars = vars(list);
    pairs::record(names, &|name| vars.get(name).cloned())
}

fn rewritten(out: &pairs::Recording) -> Vec<&str> {
    out.rewrite.iter().map(|pair| pair.host_var.as_str()).collect()
}

#[test]
fn a_url_and_a_pair_of_one_server_both_go_to_the_proxy() {
    let url = ("DATABASE_URL", "postgres://u:s3cret@db.live:5432/x");
    let out = record(&EnvNames::default(), &[url, ("PGHOST", "DB.live")]);
    assert!(out.source(Postgres).is_none() && out.hidden.is_empty());
    assert_eq!(rewritten(&out), ["PGHOST"]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    // Another server stays as it is, and the message names variables only.
    let out = record(&EnvNames::default(), &[url, ("PGHOST", "other.live")]);
    assert_eq!(rewritten(&out), [] as [&str; 0]);
    let said = out.warnings.join("\n");
    assert!(said.contains("$PGHOST and $DATABASE_URL name different servers"), "{said}");
    assert!(!said.contains(".live") && !said.contains("s3cret"), "{said}");
}

#[test]
fn a_configured_pair_wins_over_a_url_of_another_server() {
    let env = Config::parse("[env]\ndatabase = \"DB_HOST:DB_PORT\"\n").unwrap().env;
    let list = [("DATABASE_URL", "postgres://u@other.live/x"), ("DB_HOST", "db.live")];
    let out = record(&env, &list);
    assert_eq!(out.source(Postgres).unwrap().url, "postgresql://db.live:5432");
    assert_eq!(out.hidden, ["DATABASE_URL"]);
    assert_eq!(rewritten(&out), ["DB_HOST"]);
}

#[test]
fn two_pairs_of_one_protocol() {
    let same = [("PGHOST", "localhost"), ("POSTGRES_HOST", "127.0.0.1")];
    let out = record(&EnvNames::default(), &same);
    assert_eq!(rewritten(&out), ["PGHOST", "POSTGRES_HOST"]);
    let two = [("PGHOST", "a.live"), ("POSTGRES_HOST", "b.live")];
    let out = record(&EnvNames::default(), &two);
    assert_eq!(out.source(Postgres).unwrap().pair.host_var, "PGHOST");
    assert_eq!(rewritten(&out), ["PGHOST"]);
    let said = out.warnings.join("\n");
    assert!(said.contains("\"POSTGRES_HOST:POSTGRES_PORT\""), "{said}");
    assert!(!said.contains(".live"), "{said}");
    // The capture keeps both names and no host.
    let shapes: Vec<_> = out.shapes.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let both = [
        ("PGHOST", "pair+postgres:///PGPORT"),
        ("POSTGRES_HOST", "pair+postgres:///POSTGRES_PORT"),
        ("reproit:pairs", ""),
    ];
    assert_eq!(shapes, both);
    // A socket directory beside a TCP pair is not the source.
    let out = record(&EnvNames::default(), &[("PGHOST", "/tmp"), ("POSTGRES_HOST", "b.live")]);
    assert_eq!(out.source(Postgres).unwrap().pair.host_var, "POSTGRES_HOST");
}

#[test]
fn tls_settings_go_upstream_and_off_for_the_app() {
    let proxy = SocketAddr::from(([127, 0, 0, 1], 9));
    let check = |list: &[(&str, &str)], url: &str, app: &[(&str, &str)]| {
        let vars = vars(list);
        let get = |name: &str| vars.get(name).cloned();
        let pair = pairs::find(&EnvNames::default(), &get).remove(0);
        assert_eq!(pair.url(&get).unwrap().unwrap(), url, "{list:?}");
        let set = pair.app_vars(proxy, &get);
        let got: Vec<_> = set.iter().skip(2).map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(got, app, "{list:?}");
    };
    check(
        &[
            ("PAPERLESS_DBHOST", "h"),
            ("PAPERLESS_DBSSLMODE", "verify-full"),
            ("PAPERLESS_DBSSLROOTCERT", "/ca dir/ca.pem"),
        ],
        "postgresql://h:5432?sslmode=verify-full&sslrootcert=%2Fca+dir%2Fca.pem",
        &[("PAPERLESS_DBSSLMODE", "disable")],
    );
    check(
        &[("MYSQL_HOST", "h"), ("MYSQL_SSL_MODE", "REQUIRED")],
        "mysql://h:3306?ssl-mode=REQUIRED",
        &[("MYSQL_SSL_MODE", "DISABLED")],
    );
    check(
        &[("REDIS_HOST", "h"), ("REDIS_TLS", "true")],
        "rediss://h:6379",
        &[("REDIS_TLS", "false")],
    );
    let off = [
        ("DB_POSTGRESDB_SSL_ENABLED", "false"),
        ("DB_POSTGRESDB_SSL_CA", ""),
        ("DB_POSTGRESDB_SSL_CERT", ""),
        ("DB_POSTGRESDB_SSL_KEY", ""),
        ("DB_POSTGRESDB_SSL_REJECT_UNAUTHORIZED", "true"),
    ];
    let pg = ("PGHOST", "h");
    check(&[pg, ("PGSSLMODE", "require")], "postgresql://h:5432?sslmode=require", &[]);
    let root = ("PGSSLROOTCERT", "/ca.pem");
    check(&[pg, root], "postgresql://h:5432?sslrootcert=%2Fca.pem", &[("PGSSLMODE", "disable")]);
    let n8n = ("DB_POSTGRESDB_HOST", "h");
    check(&[n8n], "postgresql://h:5432", &[]);
    let enabled = ("DB_POSTGRESDB_SSL_ENABLED", "true");
    check(&[n8n, enabled], "postgresql://h:5432?sslmode=verify-full", &off);
    let unchecked = ("DB_POSTGRESDB_SSL_REJECT_UNAUTHORIZED", "false");
    check(&[n8n, unchecked], "postgresql://h:5432?sslmode=require", &off);
    let client = [n8n, ("DB_POSTGRESDB_SSL_CERT", "pem")];
    let out = record(&EnvNames::default(), &client);
    assert!(out.sources.is_empty() && rewritten(&out).is_empty());
    assert!(out.warnings.join("").contains("client certificate"), "{:?}", out.warnings);
}

fn addrs() -> Addrs {
    let addr = |port| Some(SocketAddr::from(([127, 0, 0, 1], port)));
    Addrs {
        control: addr(1).unwrap(),
        http: addr(2).unwrap(),
        postgres: addr(3),
        redis: addr(4),
        mysql: addr(5),
        mssql: None,
        mongodb: None,
        nats: None,
        amqp: None,
        kafka: None,
    }
}

fn get<'a>(env: &'a AppEnv, name: &str) -> Option<&'a str> {
    env.set.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

/// The variables that replay gives for the pairs.
fn replay(
    shell: &[(&str, &str)],
    files: &[(&str, &str)],
    used: &[Protocol],
    recorded: Option<&[(&str, &str)]>,
) -> AppEnv {
    let shell = vars(shell);
    let shell = |name: &str| shell.get(name).cloned();
    let files: Vec<_> = files.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    let recorded: Option<BTreeMap<String, String>> =
        recorded.map(|r| r.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect());
    let mut env = AppEnv::default();
    let capture = Replayed {
        shell: &shell,
        files: &files,
        used,
        redis_called: used.contains(&Redis),
        recorded: recorded.as_ref(),
        has_ca: true,
    };
    pairs::replay(&mut env, &addrs(), &EnvNames::default(), capture);
    env
}

fn assert_proxied(env: &AppEnv, host: &str, port: &str, proxy: &str) {
    assert_eq!((get(env, host), get(env, port)), (Some("127.0.0.1"), Some(proxy)), "{env:?}");
}

#[test]
fn replay_points_each_pair_at_its_proxy() {
    let shell = [("PGHOST", "db.live"), ("MYSQL_HOST", "my.live"), ("REDIS_HOST", "cache.live")];
    let env = replay(&shell, &[], &[Postgres, Mysql, Redis], None);
    assert_proxied(&env, "PGHOST", "PGPORT", "3");
    assert_proxied(&env, "MYSQL_HOST", "MYSQL_PORT", "5");
    assert_proxied(&env, "REDIS_HOST", "REDIS_PORT", "4");
    assert_eq!(get(&env, "PGCHANNELBINDING"), Some("disable"));
    // Values from a `.env` file alone.
    let env = replay(&[], &[("PGHOST", "db.live"), ("pgport", "6000")], &[], Some(&[]));
    assert_proxied(&env, "PGHOST", "PGPORT", "3");
    // A clean shell: the names of the capture are enough.
    let recorded =
        [("DB_HOST", "pair+mysql:///DB_PORT"), ("REDIS_HOST", "pair+redis:///REDIS_PORT")];
    let env = replay(&[], &[], &[Mysql], Some(&recorded));
    assert_proxied(&env, "DB_HOST", "DB_PORT", "5");
    assert_proxied(&env, "REDIS_HOST", "REDIS_PORT", "4");
    // The capture settles a type that this machine cannot tell.
    let env = replay(&[("DB_HOST", "db.live")], &[], &[], Some(&recorded));
    assert_proxied(&env, "DB_HOST", "DB_PORT", "5");
    // A socket and a host with a port reach no real server.
    let env = replay(&[("PGHOST", "/tmp"), ("DB_HOST", "h:5432")], &[], &[], None);
    assert_proxied(&env, "PGHOST", "PGPORT", "3");
    assert_eq!(get(&env, "DB_HOST"), Some("127.0.0.1:3"));
    // A type that is not clear gets an address that refuses connections.
    let env = replay(&[("DB_HOST", "db.live")], &[], &[Postgres], None);
    assert_proxied(&env, "DB_HOST", "DB_PORT", "1");
}

#[test]
fn replay_removes_a_pair_that_the_recorded_app_did_not_have() {
    let marked = Some(&[("reproit:pairs", "")][..]);
    let env = replay(&[("PAPERLESS_DBHOST", "db.live")], &[], &[], marked);
    assert!(env.set.is_empty(), "{env:?}");
    assert_eq!(env.unset, ["PAPERLESS_DBHOST", "PAPERLESS_DBPORT"]);
    // A capture of an older CLI names no pair, also when its app had one.
    let env = replay(&[("PAPERLESS_DBHOST", "db.live")], &[], &[], Some(&[]));
    assert_proxied(&env, "PAPERLESS_DBHOST", "PAPERLESS_DBPORT", "3");
    // A Redis that the capture does not use is left to the queue stand-in.
    let env = replay(&[("REDIS_HOST", "cache.live")], &[], &[Postgres], None);
    assert!(env.set.is_empty() && env.unset.is_empty(), "{env:?}");
}

/// An app that recorded a pair and no URL may switch to a URL variable when one is set.
#[test]
fn a_recorded_pair_gets_no_url_variable() {
    let recorded = BTreeMap::from([("PGHOST".to_owned(), "pair+postgres:///PGPORT".to_owned())]);
    let mode = EnvMode::Replay {
        port_env: "PORT",
        port: 9,
        used: &[Postgres],
        recorded: Some(&recorded),
        mongo_db: None,
        exported: false,
    };
    let env = app_env(&mode, &addrs(), &EnvNames::default(), &|_| None, None).unwrap();
    assert_eq!(get(&env, "DATABASE_URL"), None, "{env:?}");
}

/// libpq connects to `PGHOSTADDR`, also for a URL.
#[test]
fn pghostaddr_points_at_the_proxy_with_a_url() {
    let vars = vars(&[("DATABASE_URL", "postgres://u@db.live/x"), ("PGHOSTADDR", "10.0.0.7")]);
    let mode = EnvMode::Record { no_proxy: "" };
    let shell = |name: &str| vars.get(name).cloned();
    let env = app_env(&mode, &addrs(), &EnvNames::default(), &shell, None).unwrap();
    assert_eq!(get(&env, "PGHOSTADDR"), Some("127.0.0.1"));
}

/// An exported file names no variables. With a Redis URL set, its Redis calls came from the URL,
/// so the Redis pair is a job queue.
#[test]
fn a_redis_pair_beside_a_redis_url_is_a_queue() {
    let shell = [("REDIS_HOST", "queue.live"), ("REDIS_URL", "redis://cache.live")];
    let env = replay(&shell, &[], &[Redis], None);
    assert!(env.set.is_empty() && env.unset.is_empty(), "{env:?}");
}
