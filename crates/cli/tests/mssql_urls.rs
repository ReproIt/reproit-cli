//! SQL Server values: `mssql://` URLs and ADO.NET connection strings.

use std::net::SocketAddr;

use reproit_cli::urls::parse_dep;
use reproit_record::Protocol;

fn proxy() -> SocketAddr {
    "127.0.0.1:7419".parse().unwrap()
}

fn dep(value: &str) -> reproit_cli::urls::DepUrl {
    parse_dep(Protocol::Mssql, value).unwrap_or_else(|err| panic!("{value}: {err:#}"))
}

/// Only the Server host and port change. Key spelling, order, spaces, and the other pairs stay.
#[test]
fn ado_rewrite_changes_only_the_server() {
    let table: &[(&str, &str, &str)] = &[
        (
            "Server=db.example,1444;Database=x;User Id=sa;Password=p;Encrypt=False",
            "db.example:1444",
            "Server=127.0.0.1,7419;Database=x;User Id=sa;Password=p;Encrypt=False",
        ),
        ("Server=db;Database=x", "db:1433", "Server=127.0.0.1,7419;Database=x;Encrypt=False"),
        (
            "data source = tcp:db,1500 ; User ID = sa ;Encrypt = no;",
            "db:1500",
            "data source = tcp:127.0.0.1,7419 ; User ID = sa ;Encrypt = False;",
        ),
        (
            "ADDR=db;Initial Catalog=x;",
            "db:1433",
            "ADDR=127.0.0.1,7419;Initial Catalog=x;Encrypt=False",
        ),
        ("Address=db,1;x=1", "db:1", "Address=127.0.0.1,7419;x=1;Encrypt=False"),
        ("Network Address=db,2", "db:2", "Network Address=127.0.0.1,7419;Encrypt=False"),
        ("Server=(local);a=b", "127.0.0.1:1433", "Server=127.0.0.1,7419;a=b;Encrypt=False"),
        ("Server=.,5000", "127.0.0.1:5000", "Server=127.0.0.1,7419;Encrypt=False"),
        ("Server=::1,1433", "[::1]:1433", "Server=127.0.0.1,7419;Encrypt=False"),
        (
            "Server=db;Password='a;b=c''d';Encrypt=True",
            "db:1433",
            "Server=127.0.0.1,7419;Password='a;b=c''d';Encrypt=False",
        ),
        (
            "Server=db;Password=\"x;Server=evil,9\";PWD={a;b}}c}",
            "db:1433",
            "Server=127.0.0.1,7419;Password=\"x;Server=evil,9\";PWD={a;b}}c};Encrypt=False",
        ),
        (
            "Server='tcp:db,1433';Database=x",
            "db:1433",
            "Server=tcp:127.0.0.1,7419;Database=x;Encrypt=False",
        ),
    ];
    for (value, upstream, app) in table {
        let parsed = dep(value);
        assert_eq!(parsed.upstream(), *upstream, "{value}");
        assert_eq!(parsed.app_url(proxy()), *app, "{value}");
    }
}

#[test]
fn ado_quoted_password_hides_a_fake_server() {
    let parsed = dep("Password='Server=evil,9;';Server=real,1434");
    assert_eq!(parsed.upstream(), "real:1434");
    assert_eq!(
        parsed.app_url(proxy()),
        "Password='Server=evil,9;';Server=127.0.0.1,7419;Encrypt=False"
    );
}

#[test]
fn ado_tls_and_trust_flags() {
    let table: &[(&str, bool, bool)] = &[
        ("Server=db", false, false),
        ("Server=db;Encrypt=True", true, false),
        ("Server=db;encrypt=YES;TrustServerCertificate=true", true, true),
        ("Server=db;Encrypt=Mandatory;Trust Server Certificate=No", true, false),
        ("Server=db;Encrypt=strict", true, false),
        ("Server=db;Encrypt=Optional;TrustServerCertificate=Yes", false, true),
        ("Server=db;Encrypt=False;TrustServerCertificate=False", false, false),
    ];
    for (value, tls, trust) in table {
        let parsed = dep(value);
        assert_eq!(parsed.wants_tls(), *tls, "{value}");
        // The key `Trust Server Certificate` has spaces, and spaces are ignored in keys.
        let want_trust = *trust;
        assert_eq!(parsed.trusts_server_certificate(), want_trust, "{value}");
        let app = parsed.app_url(proxy());
        assert!(app.to_ascii_lowercase().contains("encrypt=false"), "{app}");
        assert!(!app.to_ascii_lowercase().contains("encrypt=true"), "{app}");
    }
    let app = dep("Server=db;Encrypt=True;TrustServerCertificate=True").app_url(proxy());
    assert_eq!(app, "Server=127.0.0.1,7419;Encrypt=False;TrustServerCertificate=True");
}

#[test]
fn urls_keep_login_and_query() {
    let table: &[(&str, &str, bool, bool, &str)] = &[
        (
            "mssql://sa:p%40ss@db:1444/shop?encrypt=true&trustServerCertificate=true&app=x",
            "db:1444",
            true,
            true,
            "mssql://sa:p%40ss@127.0.0.1:7419/shop?encrypt=false&trustServerCertificate=true&app=x",
        ),
        (
            "sqlserver://sa:p@db/shop",
            "db:1433",
            false,
            false,
            "sqlserver://sa:p@127.0.0.1:7419/shop?encrypt=false",
        ),
        (
            "sqlserver://db?Encrypt=Strict#f",
            "db:1433",
            true,
            false,
            "sqlserver://127.0.0.1:7419?Encrypt=false#f",
        ),
        (
            "mssql://db/x?encrypt=false",
            "db:1433",
            false,
            false,
            "mssql://127.0.0.1:7419/x?encrypt=false",
        ),
    ];
    for (value, upstream, tls, trust, app) in table {
        let parsed = dep(value);
        assert_eq!(parsed.upstream(), *upstream, "{value}");
        assert_eq!(parsed.wants_tls(), *tls, "{value}");
        assert_eq!(parsed.trusts_server_certificate(), *trust, "{value}");
        assert_eq!(parsed.app_url(proxy()), *app, "{value}");
    }
}

#[test]
fn ado_ipv6_proxy_address_has_no_brackets() {
    let addr: SocketAddr = "[::1]:7419".parse().unwrap();
    assert_eq!(dep("Server=db").app_url(addr), "Server=::1,7419;Encrypt=False");
}

#[test]
fn bad_sql_server_values_are_refused_with_a_reason() {
    let bad: &[(&str, &str)] = &[
        ("Server=db\\SQLEXPRESS;Database=x", "named instances"),
        ("Server=tcp:db\\inst,1433", "named instances"),
        ("Server=np:\\\\db\\pipe\\sql\\query", "only TCP"),
        ("Server=lpc:db", "only TCP"),
        ("Server=db,notaport", "bad port"),
        ("Server=db,0", "bad port"),
        ("Server=db,70000", "bad port"),
        ("Server=db:1433", "comma"),
        ("Database=x;User Id=sa", "no Server"),
        ("Server=db;Password='open", "not closed"),
        ("Server=db;Password='x'y", "after a closing quote"),
        ("Server", "no ="),
        ("Server=", "no host"),
        ("mssql://db:0/x", "bad port"),
    ];
    for (value, want) in bad {
        let err = format!("{:#}", parse_dep(Protocol::Mssql, value).unwrap_err());
        assert!(err.contains(want), "{value}: {err}");
    }
}

#[test]
fn database_is_read_and_set() {
    let table: &[(&str, Option<&str>, &str)] = &[
        ("Server=db;Initial Catalog=a;X=1", Some("a"), "Server=db;Initial Catalog=b;X=1"),
        ("Server=db;Database=a", Some("a"), "Server=db;Database=b"),
        ("Server=db;", None, "Server=db;Database=b"),
        ("mssql://u:p@db:1/a?x=1", Some("a"), "mssql://u:p@db:1/b?x=1"),
        ("mssql://db", None, "mssql://db:1433/b"),
    ];
    for (value, want, set) in table {
        let parsed = dep(value);
        assert_eq!(parsed.mssql_database().as_deref(), *want, "{value}");
        assert_eq!(parsed.with_mssql_database("b"), *set, "{value}");
    }
}
