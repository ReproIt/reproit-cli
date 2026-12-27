//! What managed platforms do to `reproit proxy`: Postgres TLS modes, URLs that it cannot proxy,
//! CI branch variables, and the death of `reproit` itself.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use reproit_cli::appenv::{Addrs, EnvMode, app_env};
use reproit_cli::config::{Config, EnvNames, PostgresTls};
use reproit_cli::report::ci_branch;
use reproit_cli::upstream::{PgRoots, PgTls, postgres_tls_of};
use reproit_cli::urls::DepUrl;

mod common;

/// `require` must not check the certificate, or RDS and Heroku fail. With no `sslmode`,
/// `PGSSLMODE` decides, else the proxy uses TLS when the server offers it.
#[test]
fn postgres_tls_follows_libpq() {
    use PgRoots::{AppFile, ProxyCa, Public, System};
    use PgTls::{Encrypt, Off, Prefer, Verify};
    // (query, `[proxy] postgres_tls`, PGSSLMODE, the CA, result)
    type Row = (&'static str, Option<PostgresTls>, Option<&'static str>, PgRoots, PgTls);
    let set = |value: &str| {
        let text = format!("[proxy]\npostgres_tls = {value:?}");
        Config::parse(&text).unwrap().proxy.postgres_tls
    };
    let table: &[Row] = &[
        ("", None, None, Public, Prefer),
        ("", None, None, AppFile, Prefer),
        // With no mode, `upstream_ca` still turns the check on.
        ("", None, None, ProxyCa, Verify),
        ("?sslmode=prefer", None, None, ProxyCa, Verify),
        // `sslrootcert=system` turns the check on.
        ("?sslrootcert=system", None, None, System, Verify),
        ("?sslmode=require&sslrootcert=system", None, None, System, Verify),
        // An explicit off switch wins over a CA.
        ("?sslmode=disable", None, None, ProxyCa, Off),
        ("?sslmode=disable", None, None, System, Off),
        ("", None, Some("disable"), ProxyCa, Off),
        ("", set("off"), None, ProxyCa, Off),
        ("", set("prefer"), None, ProxyCa, Prefer),
        ("?sslmode=allow", None, None, Public, Prefer),
        ("?sslmode=disable", None, Some("require"), Public, Off),
        ("?sslmode=require", None, Some("disable"), Public, Encrypt),
        ("?sslmode=require", None, Some("typo"), Public, Encrypt),
        ("?sslmode=no-verify", None, None, Public, Encrypt),
        ("?ssl=require", None, None, Public, Encrypt),
        ("?ssl=true", None, None, Public, Verify),
        ("?sslmode=require", None, None, AppFile, Verify),
        ("?sslmode=require&sslaccept=strict", None, None, Public, Verify),
        ("?sslmode=verify-ca", None, None, Public, Verify),
        ("?sslmode=VERIFY-FULL", None, None, Public, Verify),
        ("", None, Some("require"), Public, Encrypt),
        ("", None, Some("verify-full"), Public, Verify),
        ("", None, Some("disable"), Public, Off),
        ("", set("require"), None, Public, Encrypt),
        ("", set("require"), None, AppFile, Verify),
        ("?sslmode=verify-full", set("require"), None, Public, Verify),
        ("?sslmode=require", set("off"), None, Public, Off),
        ("?sslmode=disable", set("prefer"), None, Public, Prefer),
    ];
    let parse = |query: &str| DepUrl::parse(&format!("postgres://u:p@db/a{query}")).unwrap();
    for (query, set, env, roots, want) in table {
        let got = postgres_tls_of(&parse(query), *set, *env, *roots).unwrap();
        assert_eq!(got, *want, "{query} {set:?} {env:?} {roots:?}");
    }
    assert!(Config::parse("[proxy]\npostgres_tls = \"on\"").is_err());
    // A typo such as `verify_full` must not become `prefer`, which checks nothing.
    for (query, set, env) in [
        ("?sslmode=verify_full", None, None),
        ("?sslmode=hunter2", set("require"), None),
        ("?ssl=verify_full", None, None),
        ("", None, Some("required")),
    ] {
        let err = postgres_tls_of(&parse(query), set, env, Public).unwrap_err().to_string();
        assert!(err.contains("verify-ca, verify-full") && !err.contains("hunter2"), "{err}");
    }
}

#[test]
fn managed_database_urls_reach_the_app_in_plaintext() {
    let proxy: SocketAddr = "127.0.0.1:7412".parse().unwrap();
    // (inherited URL, needs TLS upstream, skips the certificate check, URL for the app)
    let table: &[(&str, bool, bool, &str)] = &[
        // Neon URLs hold channel_binding=require, which no proxy can pass on.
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
        // PlanetScale URLs use the Prisma and mysql2 options. A missed option sends the login in
        // plaintext.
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

/// A Unix socket in the query takes the driver around the proxy, so record mode refuses it.
/// No error may show the password, because record mode prints it.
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

/// The app must not inherit `PGSSLMODE=verify-full`, or it refuses the proxy.
#[test]
fn pgsslmode_does_not_reach_the_loopback_leg() {
    let env = postgres_env("verify-full", true);
    assert_eq!((&*env["PGSSLMODE"], &*env["PGCHANNELBINDING"]), ("prefer", "disable"));
    assert_eq!(postgres_env("require", false)["PGSSLMODE"], "disable");
    assert!(!postgres_env("disable", true).contains_key("PGSSLMODE"), "it stays as inherited");
}

/// GitLab and Buildkite set their own branch variables. On a GitHub push, `GITHUB_HEAD_REF`
/// is set and empty.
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

/// One backend URL that the proxy cannot use must not stop the app. The app gets that variable
/// unchanged, and the other backends are still recorded.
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

/// An app whose `reproit` is killed must end too, not run on with dead proxy ports.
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

/// An app that turns TLS on gets TLS to a proxy that checks no certificate. The proxy must say
/// so once, and not for an app that it refuses TLS.
#[test]
fn unverified_postgres_tls_is_said_once() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Command, Stdio};
    const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    // A server without TLS: it answers an SSLRequest with `N`.
    std::thread::spawn(move || {
        for mut conn in server.incoming().flatten() {
            std::thread::spawn(move || {
                let mut head = [0u8; 8];
                if conn.read_exact(&mut head).is_ok() && head == SSL_REQUEST {
                    let _ = conn.write_all(b"N");
                    let _ = conn.read(&mut head);
                }
            });
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(common::reproit(dir, &[], &["init"]).status.success());
    for (mode, answer, warnings) in [("disable", b'S', 1), ("prefer", b'N', 0)] {
        let url = format!("postgres://u:p@{addr}/d?sslmode={mode}");
        let mut proxy = Command::new(env!("CARGO_BIN_EXE_reproit"))
            .arg("proxy")
            .current_dir(dir)
            .env("DATABASE_URL", url)
            .env_remove("REPROIT_KEY")
            .env_remove("PGSSLMODE")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(proxy.stdout.take().unwrap()).lines();
        let url = lines.find_map(|l| l.unwrap().strip_prefix("DATABASE_URL=").map(str::to_owned));
        let app = DepUrl::parse(&url.unwrap()).unwrap().upstream();
        for _ in 0..2 {
            let mut conn = TcpStream::connect(&app).unwrap();
            conn.write_all(&SSL_REQUEST).unwrap();
            let mut got = [0u8];
            conn.read_exact(&mut got).unwrap();
            assert_eq!(got[0], answer, "{mode}");
        }
        proxy.kill().unwrap();
        let mut said = String::new();
        proxy.stderr.take().unwrap().read_to_string(&mut said).unwrap();
        proxy.wait().unwrap();
        assert_eq!(said.matches("does not check the certificate").count(), warnings, "{said}");
    }
}

/// `upstream_ca` is often set for an HTTPS server, and it also makes Postgres need TLS. The error
/// for a server without TLS must name it, but not when the URL asks for TLS itself.
#[test]
fn a_server_without_tls_names_upstream_ca_when_only_that_requires_it() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Command, Stdio};

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    std::thread::spawn(move || {
        for conn in server.incoming() {
            let mut conn = conn.unwrap();
            let _ = conn.read_exact(&mut [0u8; 8]);
            let _ = conn.write_all(b"N");
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(common::reproit(dir, &[], &["init"]).status.success());
    common::edit_config(dir, "[proxy]\n", "[proxy]\nupstream_ca = \".reproit/ca.pem\"\n");
    let by_ca = "does not support SSL, but [proxy] upstream_ca requires it. For a server without \
        SSL, set [proxy] postgres_tls = \"prefer\", or add sslmode=disable";
    for (query, want) in [("", by_ca), ("?sslmode=require", "SSL, but SSL is required")] {
        let mut proxy = Command::new(env!("CARGO_BIN_EXE_reproit"))
            .arg("proxy")
            .current_dir(dir)
            .env("DATABASE_URL", format!("postgres://u:p@{addr}/d{query}"))
            .env_remove("REPROIT_KEY")
            .env_remove("PGSSLMODE")
            .env_remove("PGSSLROOTCERT")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(proxy.stdout.take().unwrap()).lines();
        let url = lines.find_map(|l| l.unwrap().strip_prefix("DATABASE_URL=").map(str::to_owned));
        let mut app = TcpStream::connect(DepUrl::parse(&url.unwrap()).unwrap().upstream()).unwrap();
        // A startup packet: its length, protocol 3.0, and `user` = `u`.
        app.write_all(b"\0\0\0\x10\0\x03\0\0user\0u\0\0").unwrap();
        let mut answer = Vec::new();
        app.read_to_end(&mut answer).unwrap();
        let answer = String::from_utf8_lossy(&answer);
        proxy.kill().unwrap();
        let mut said = String::new();
        proxy.stderr.take().unwrap().read_to_string(&mut said).unwrap();
        proxy.wait().unwrap();
        assert!(said.contains(want), "{query}: {said}");
        assert!(answer.contains(want), "{query}: {answer:?}");
    }
}
