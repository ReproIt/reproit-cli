//! Secrets, terminal control, and downgrades: what a hostile value, capture, or mirror must not
//! get out of `reproit`.

use reproit_cli::project::Project;
use reproit_cli::urls::{DepUrl, parse_dep};
use reproit_record::{Capture, ErrorIdentity, Protocol};

mod common;

/// Regression: a mistyped connection string printed its password to the logs.
#[test]
fn parse_errors_hold_no_input_text() {
    let mssql = [
        "Server=db;Password={abc}Sup3rSecret",
        "Server=db;Sup3rSecret",
        "Server=db Password=Sup3rSecret,x",
        "Server=np:Sup3rSecret",
        "Server=db\\Sup3rSecret",
        "Server=db:1433;x={Sup3rSecret}",
        "Server=db,Sup3rSecret",
        "Server=,1;Password=Sup3rSecret",
    ];
    let kafka = ["user:Sup3rSecret@a:1,b:2", "Sup3rSecret=x://host"];
    let cases = mssql.map(|v| (Protocol::Mssql, v)).into_iter();
    for (protocol, value) in cases.chain(kafka.map(|v| (Protocol::Kafka, v))) {
        let err = format!("{:#}", parse_dep(protocol, value).unwrap_err());
        assert!(!err.contains("Sup3rSecret"), "{value}: {err}");
    }
    let err = format!("{:#}", parse_dep(Protocol::Mssql, mssql[0]).unwrap_err());
    assert!(err.contains("at byte 24"), "{err}");
}

/// Regression: `tls=True` went in plaintext on both legs.
#[test]
fn mongo_tls_options_ignore_case() {
    for query in ["tls=True", "TLS=true", "Ssl=TRUE"] {
        let url = DepUrl::parse(&format!("mongodb://u:p@db/a?{query}")).unwrap();
        assert!(url.wants_tls(), "{query}");
        let app = url.app_url("127.0.0.1:7415".parse().unwrap());
        assert!(!app.to_ascii_lowercase().contains("tls=") && !app.contains("Ssl="), "{app}");
    }
}

/// Regression: `TrustServerCertificate` skipped the check that `Encrypt=Strict` always makes.
#[test]
fn sql_server_strict_always_checks_the_certificate() {
    for value in [
        "Server=db;Encrypt=Strict;TrustServerCertificate=True",
        "mssql://u:p@db/a?encrypt=strict&trustServerCertificate=true",
    ] {
        let url = parse_dep(Protocol::Mssql, value).unwrap();
        assert!(url.wants_tls() && !url.trusts_server_certificate(), "{value}");
    }
}

/// Regression: the scheme of a recorded shape was not checked, so a capture could point a
/// replayed app at a remote host.
#[test]
fn a_recorded_shape_cannot_change_the_host() {
    let proxy = "127.0.0.1:7413".parse().unwrap();
    for shape in ["redis://evil.example#:///", "redis://evil.example/:///0", "1x:///", ":///"] {
        let url = DepUrl::parse("redis://u:p@cache/0").unwrap().with_shape(shape);
        assert_eq!(url.app_url(proxy), "redis://u:p@127.0.0.1:7413/0", "{shape}");
        let mut capture = common::failed_capture(1_797_166_490_000, None);
        capture.backend_env = Some([("REDIS_URL".to_owned(), shape.to_owned())].into());
        let json = serde_json::to_vec(&capture).unwrap();
        assert!(Capture::from_json(&json).is_err(), "{shape}");
    }
    let ado = parse_dep(Protocol::Mssql, "Server=db;Database=a").unwrap();
    let app = ado.with_shape("mssql:///a;Failover Partner=evil").app_url(proxy);
    assert!(!app.contains("evil"), "{app}");
    assert_eq!(DepUrl::parse("Redis://cache:1/0").unwrap().shape(), "redis:///0");
}

/// Regression: captured text reached the terminal as it was, so it could retitle the window or
/// hide lines.
#[tokio::test]
async fn captured_text_cannot_control_the_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(common::reproit(dir, &[], &["init"]).status.success());
    let project = Project::at(dir.to_path_buf()).unwrap();
    let mut capture = common::failed_capture(1_797_166_490_000, None);
    let message = "\x1b]0;PWNED\x07\x1b[2K\r\u{9b}2J\u{7f}\u{202e}txt\nPASS (9 checks)";
    capture.request.target = "/x\x1b[31m".to_owned();
    capture.outcome.error = Some(ErrorIdentity {
        kind: "Type\x1bError".to_owned(),
        message: message.to_owned(),
        frame: None,
    });
    project.store.save(&capture).await.unwrap();
    let hostile =
        |text: &str| text.chars().any(|c| (c.is_control() && c != '\n') || c == '\u{202e}');
    let list = common::text(&common::reproit(dir, &[], &["list"]));
    assert!(!hostile(&list) && list.contains("PWNED"), "{list:?}");
    assert_eq!(list.lines().count(), 1, "a line break forged a row: {list:?}");
    let flag = "a=\x1b]0;x\x07";
    let failed = common::reproit(dir, &[], &["trace", "t1", "--service", flag]);
    assert_eq!(failed.status.code(), Some(2));
    assert!(!hostile(&common::text(&failed)), "{failed:?}");
    let json = common::reproit(dir, &[], &["list", "--json"]).stdout;
    let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(json["bugs"][0]["error"]["message"], message, "JSON keeps the text");
}

/// Regression: `install.sh` followed any protocol, so a plain HTTP mirror could serve the binary
/// and its checksum.
#[cfg(unix)]
#[test]
fn the_installer_refuses_plain_http() {
    let mirror = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    mirror.set_nonblocking(true).unwrap();
    let base = format!("http://{}", mirror.local_addr().unwrap());
    let tmp = tempfile::tempdir().unwrap();
    let out = std::process::Command::new("sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh"))
        .env("REPROIT_DOWNLOAD_BASE", base)
        .env("REPROIT_VERSION", "v0.0.0")
        .env("REPROIT_INSTALL_DIR", tmp.path())
        .env("no_proxy", "127.0.0.1")
        // Without the fix curl connects and then waits for a reply that never comes.
        .env("CURL_HOME", tmp.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = out.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let asked = loop {
        if mirror.accept().is_ok() {
            break true;
        }
        if child.try_wait().unwrap().is_some() {
            break false;
        }
        assert!(std::time::Instant::now() < deadline, "install.sh did not end");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let _ = child.kill();
    assert!(!child.wait().unwrap().success());
    assert!(!asked, "install.sh asked a plain HTTP mirror");
}
