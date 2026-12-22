//! What managed platforms do to `reproit proxy`: Postgres TLS modes, URLs that it cannot proxy,
//! CI branch variables, and the death of `reproit` itself.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use reproit_cli::appenv::{Addrs, EnvMode, app_env};
use reproit_cli::config::{Config, EnvNames, PostgresTls};
use reproit_cli::report::ci_branch;
use reproit_cli::upstream::{PgTls, postgres_tls_of};
use reproit_cli::urls::DepUrl;

mod common;

/// Regression: `sslmode=require` checked the certificate, so RDS and Heroku failed, a URL with no
/// `sslmode` went to Heroku in plaintext, and `PGSSLMODE` was ignored.
#[test]
fn postgres_tls_follows_libpq() {
    use PgTls::{Encrypt, Off, Prefer, Verify};
    // (query, `[proxy] postgres_tls`, PGSSLMODE, a CA file is set, result)
    type Row = (&'static str, Option<PostgresTls>, Option<&'static str>, bool, PgTls);
    let set = |value: &str| {
        let text = format!("[proxy]\npostgres_tls = {value:?}");
        Config::parse(&text).unwrap().proxy.postgres_tls
    };
    let table: &[Row] = &[
        ("", None, None, false, Prefer),
        ("", None, None, true, Prefer),
        ("?sslmode=allow", None, None, false, Prefer),
        ("?sslmode=disable", None, Some("require"), false, Off),
        ("?sslmode=require", None, Some("disable"), false, Encrypt),
        ("?sslmode=no-verify", None, None, false, Encrypt),
        ("?ssl=require", None, None, false, Encrypt),
        ("?ssl=true", None, None, false, Verify),
        ("?sslmode=require", None, None, true, Verify),
        ("?sslmode=require&sslaccept=strict", None, None, false, Verify),
        ("?sslmode=verify-ca", None, None, false, Verify),
        ("?sslmode=verify-full", None, None, false, Verify),
        ("", None, Some("require"), false, Encrypt),
        ("", None, Some("verify-full"), false, Verify),
        ("", None, Some("disable"), false, Off),
        ("", set("require"), None, false, Encrypt),
        ("", set("require"), None, true, Verify),
        ("?sslmode=verify-full", set("require"), None, false, Verify),
        ("?sslmode=require", set("off"), None, false, Off),
        ("?sslmode=disable", set("prefer"), None, false, Prefer),
    ];
    for (query, set, env, has_ca, want) in table {
        let url = DepUrl::parse(&format!("postgres://u:p@db/a{query}")).unwrap();
        assert_eq!(postgres_tls_of(&url, *set, *env, *has_ca), *want, "{query} {set:?} {env:?}");
    }
    assert!(Config::parse("[proxy]\npostgres_tls = \"on\"").is_err());
}

#[test]
fn managed_database_urls_reach_the_app_in_plaintext() {
    let proxy: SocketAddr = "127.0.0.1:7412".parse().unwrap();
    // (inherited URL, needs TLS upstream, skips the certificate check, URL for the app)
    let table: &[(&str, bool, bool, &str)] = &[
        // Regression: Neon URLs hold channel_binding=require, which no proxy can pass on.
        (
            "postgresql://u:p@ep.neon.tech/d?sslmode=require&channel_binding=require",
            true,
            false,
            "postgresql://u:p@127.0.0.1:7412/d?sslmode=disable&channel_binding=disable",
        ),
        (
            "postgresql+psycopg2://u@db/d?sslmode=require&sslnegotiation=direct",
            true,
            false,
            "postgresql+psycopg2://u@127.0.0.1:7412/d?sslmode=disable",
        ),
        (
            "postgresql+asyncpg://db/d?ssl=require",
            true,
            false,
            "postgresql+asyncpg://127.0.0.1:7412/d",
        ),
        // Regression: the Prisma and mysql2 options of PlanetScale URLs were not known, so the
        // proxy sent the login in plaintext.
        ("mysql://u:p@ps/d?sslaccept=strict", true, false, "mysql://u:p@127.0.0.1:7412/d"),
        (
            "mysql://ps/d?x=1&sslaccept=accept_invalid_certs",
            true,
            true,
            "mysql://127.0.0.1:7412/d?x=1",
        ),
        (
            "mysql://ps/d?ssl={\"rejectUnauthorized\":true}",
            true,
            false,
            "mysql://127.0.0.1:7412/d?ssl=false",
        ),
    ];
    for (url, tls, trusts, app) in table {
        let parsed = DepUrl::parse(url).unwrap_or_else(|err| panic!("{url}: {err:#}"));
        assert_eq!(parsed.wants_tls(), *tls, "{url}");
        assert_eq!(parsed.trusts_server_certificate(), *trusts, "{url}");
        assert_eq!(parsed.app_url(proxy), *app, "{url}");
    }
}

/// Regression: a Unix socket in the query passed through, so the driver went around the proxy
/// and nothing said so. No error may show the password, because record mode prints it.
#[test]
fn unix_socket_urls_are_refused_with_the_fix() {
    for url in [
        "postgresql://u:hunter2@/d?host=/cloudsql/p:r:i",
        "postgresql+psycopg2://u:hunter2@localhost/d?host=/cloudsql/p:r:i",
        "postgres://u:hunter2@%2Fcloudsql%2Fp/d",
        "mysql+pymysql://u:hunter2@localhost/d?unix_socket=/cloudsql/p:r:i",
        "mysql://u:hunter2@localhost/d?socket=/cloudsql/p:r:i",
    ] {
        let err = format!("{:#}", DepUrl::parse(url).unwrap_err());
        assert!(err.contains("Cloud SQL Auth Proxy"), "{url}: {err}");
        assert!(!err.contains("hunter2"), "{err}");
    }
    for url in ["postgres://u:hunter2@db:x/d", "x://u:hunter2@db/d", "u:hunter2@db"] {
        let err = format!("{:#}", DepUrl::parse(url).unwrap_err());
        assert!(!err.contains("hunter2"), "{err}");
    }
}

/// The environment of an app with a Postgres URL and `PGSSLMODE=pgsslmode`.
fn postgres_env(pgsslmode: &'static str, has_ca: bool) -> BTreeMap<String, String> {
    let any: SocketAddr = "127.0.0.1:7412".parse().unwrap();
    let addrs = Addrs {
        control: any,
        http: any,
        postgres: Some(any),
        redis: None,
        mysql: None,
        mssql: None,
        mongodb: None,
        nats: None,
        amqp: None,
        kafka: None,
    };
    let shell = |name: &str| match name {
        "DATABASE_URL" => Some("postgres://u:p@db/d".to_owned()),
        "PGSSLMODE" => Some(pgsslmode.to_owned()),
        _ => None,
    };
    let bundle = has_ca.then(|| std::path::Path::new("ca.pem"));
    let mode = EnvMode::Record { no_proxy: "" };
    let env = app_env(&mode, &addrs, &EnvNames::default(), &shell, bundle).unwrap();
    env.set.into_iter().collect()
}

/// Regression: the app inherited `PGSSLMODE=verify-full` and refused the proxy.
#[test]
fn pgsslmode_does_not_reach_the_loopback_leg() {
    let env = postgres_env("verify-full", true);
    assert_eq!((&*env["PGSSLMODE"], &*env["PGCHANNELBINDING"]), ("prefer", "disable"));
    assert_eq!(postgres_env("require", false)["PGSSLMODE"], "disable");
    assert!(!postgres_env("disable", true).contains_key("PGSSLMODE"), "it stays as inherited");
}

/// Regression: GitLab and Buildkite jobs failed with "no CI branch variable", and so did a
/// GitHub push, where `GITHUB_HEAD_REF` is set and empty.
#[test]
fn the_branch_comes_from_any_ci_service() {
    type Row = (&'static [(&'static str, &'static str)], Option<&'static str>);
    let table: &[Row] = &[
        (&[("GITHUB_HEAD_REF", ""), ("GITHUB_REF_NAME", "main")], Some("main")),
        (&[("GITHUB_HEAD_REF", "fix"), ("GITHUB_REF_NAME", "7/merge")], Some("fix")),
        (&[("CI_COMMIT_REF_NAME", "main")], Some("main")),
        (
            &[
                ("CI_COMMIT_REF_NAME", "refs/merge-requests/1/head"),
                ("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME", "fix"),
            ],
            Some("fix"),
        ),
        (&[("BUILDKITE_BRANCH", "main")], Some("main")),
        (&[], None),
    ];
    for (vars, want) in table {
        let env = |name: &str| vars.iter().find(|v| v.0 == name).map(|v| v.1.to_owned());
        assert_eq!(ci_branch(&env).as_deref(), *want, "{vars:?}");
    }
}

/// Regression: one backend URL that the proxy cannot use stopped the whole app. Now the app gets
/// that variable unchanged, and the other backends are still recorded.
#[cfg(unix)]
#[test]
fn a_url_that_cannot_be_proxied_leaves_the_app_running() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(common::reproit(dir, &[], &["init", "--", "true"]).status.success());
    let mysql = "mysql://u:hunter2@localhost/d?socket=/cloudsql/p:r:i";
    let env = [("MYSQL_URL", mysql), ("REDIS_URL", "redis://cache:6379")];
    let app = "echo \"$MYSQL_URL $REDIS_URL\" > seen.txt; exit 7";
    let out = common::reproit(dir, &env, &["proxy", "--", "sh", "-c", app]);
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    let seen = std::fs::read_to_string(dir.join("seen.txt")).unwrap();
    assert!(seen.starts_with(&format!("{mysql} redis://127.0.0.1:")), "{seen}");
    let text = common::text(&out);
    assert!(text.contains("$MYSQL_URL is not recorded"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
}

/// Regression: an app whose `reproit` was killed kept running with dead proxy ports.
#[cfg(target_os = "linux")]
#[test]
fn the_app_ends_when_reproit_is_killed() {
    use std::process::Command;
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(common::reproit(dir, &[], &["init", "--", "true"]).status.success());
    let mut proxy = Command::new(env!("CARGO_BIN_EXE_reproit"))
        .args(["proxy", "--", "sh", "-c", "echo $$ > pid.tmp; mv pid.tmp pid; exec sleep 60"])
        .current_dir(dir)
        .env_remove("REPROIT_KEY")
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait("the app starts", &|| dir.join("pid").exists());
    let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
    let stat = format!("/proc/{}/stat", pid.trim());
    assert!(std::fs::read_to_string(&stat).is_ok(), "the app runs");
    proxy.kill().unwrap();
    proxy.wait().unwrap();
    // A container may have no init that reaps the app, and then it stays as a zombie.
    wait("the app ends", &|| std::fs::read_to_string(&stat).map_or(true, |s| s.contains(") Z ")));
}

/// The step that ties the app to `reproit` must not change how a failed start looks.
#[test]
fn an_app_that_cannot_start_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(common::reproit(tmp.path(), &[], &["init", "--", "true"]).status.success());
    let out = common::reproit(tmp.path(), &[], &["proxy", "--", "no-such-program"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(common::text(&out).contains("cannot start the app \"no-such-program\""), "{out:?}");
}

/// The default random source of aws-lc measures CPU timing and aborts the process when a busy
/// machine fails its test, which ended `reproit` on Windows. `.cargo/config.toml` turns it off.
#[test]
fn the_build_uses_the_random_source_of_the_system() {
    assert_eq!(option_env!("AWS_LC_SYS_NO_JITTER_ENTROPY"), Some("1"));
}
