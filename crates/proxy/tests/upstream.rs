//! An upstream that the proxy cannot reach: one clear line on stderr for each proxy, no login in
//! it, and an end to a connection that hangs.

mod common;

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, TestCa, get, http_proxy, pg_startup_message, start_with};
use reproit_proxy::{
    HttpMode, Mode, MysqlProxy, PostgresProxy, RedisProxy, Stats, UpstreamTls, WireProxy,
    encode_packet, set_upstream_timeout_ms,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Sends `hello` through `proxy` twice, so that the rate limit shows, and waits for the close.
async fn refused<P: WireProxy>(proxy: P, name: &'static str, env: &str, hello: &[u8]) {
    let stats = Stats::named(name, Some(env.to_owned()));
    let (addr, _) = start_with(proxy, &Arc::new(FakeHub::default()), stats).await;
    for _ in 0..2 {
        let mut client = TcpStream::connect(addr).await.unwrap();
        // The proxy can close first, which fails these calls and is no error here.
        let _ = client.write_all(hello).await;
        let mut rest = Vec::new();
        let closed = client.read_to_end(&mut rest);
        let _ = tokio::time::timeout(Duration::from_secs(5), closed).await.expect("it hangs");
    }
}

fn plain(upstream: &str) -> Mode {
    Mode::Record { upstream: upstream.to_owned(), tls: None }
}

fn checked(upstream: &str) -> Mode {
    let tls = UpstreamTls::new("localhost", None).unwrap();
    Mode::Record { upstream: upstream.to_owned(), tls: Some(Arc::new(tls)) }
}

/// A server whose certificate no trusted CA signed. It writes `first`, and reads `skip` bytes,
/// before the handshake.
async fn untrusted(first: Vec<u8>, skip: usize) -> String {
    let acceptor = TestCa::new("localhost").acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            tcp.write_all(&first).await.unwrap();
            if tcp.read_exact(&mut vec![0; skip]).await.is_ok() {
                let _ = acceptor.accept(tcp).await;
            }
        }
    });
    format!("localhost:{port}")
}

fn mysql_greeting() -> Vec<u8> {
    let mut p = b"\x0a8.4.3\0\x07\0\0\0abcdefgh\0".to_vec();
    p.extend([255, 255, 255, 2, 0, 255, 255, 21]);
    p.extend([0; 10]);
    p.extend(b"ijklmnopqrst\0caching_sha2_password\0");
    encode_packet(0, &p)
}

#[tokio::test]
async fn unreachable_upstreams() {
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().to_string();
    let hello = pg_startup_message();
    refused(PostgresProxy::new(plain(&free)), "postgres", "DATABASE_URL", &hello).await;
    refused(MysqlProxy { mode: plain(&free) }, "mysql", "MYSQL_URL", b"").await;
    refused(RedisProxy { mode: plain("no-such-host.invalid:6379") }, "redis", "CACHE_URL", b"")
        .await;

    let server = untrusted(vec![], 0).await;
    refused(RedisProxy { mode: checked(&server) }, "redis", "REDIS_URL", b"").await;
    // The `SSLRequest` of MySQL is a 4 byte header and 32 bytes.
    let mysql = untrusted(mysql_greeting(), 36).await;
    let caps = (0x200u32 | 0x8000 | 1 << 24).to_le_bytes();
    let login = encode_packet(1, &[&caps[..], &[0; 28], b"fake-user\0\0"].concat());
    refused(MysqlProxy { mode: checked(&mysql) }, "mysql", "MYSQL_URL", &login).await;

    let stats = Stats::named("http", None);
    let proxy = http_proxy(HttpMode::Record, None);
    let (addr, _) = start_with(proxy, &Arc::new(FakeHub::default()), stats).await;
    assert!(get(addr, &format!("https://{server}/fake-path?fake-token")).await.contains(" 502 "));
}

/// Runs the test above in a child process, because the warnings go to stderr.
#[test]
fn each_failed_upstream_gets_one_line_that_says_what_to_check() {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "unreachable_upstreams", "--nocapture"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<_> = stderr.lines().filter(|l| l.starts_with("reproit: ")).collect();
    let ca = "For a private CA, set [proxy] upstream_ca = \"ca.pem\".";
    let want = [
        ("reproit: postgres: cannot connect to 127.0.0.1:", ". Check DATABASE_URL."),
        ("reproit: mysql: cannot connect to 127.0.0.1:", ". Check MYSQL_URL."),
        ("reproit: redis: cannot connect to no-such-host.invalid:6379: ", ". Check CACHE_URL."),
        ("reproit: localhost: certificate not trusted: ", ca),
        ("reproit: localhost: certificate not trusted: ", ca),
        ("reproit: localhost: certificate not trusted: ", ca),
    ];
    assert_eq!(lines.len(), want.len(), "{stderr}");
    for (line, (start, end)) in lines.iter().zip(want) {
        assert!(line.starts_with(start) && line.ends_with(end), "{line}");
    }
    assert!(!stderr.contains("fake-"), "{stderr}");
}

/// A connect or a TLS handshake with no answer ends by a proxy timeout, not only by the OS.
#[tokio::test]
async fn a_silent_upstream_ends_at_the_upstream_timeout() {
    set_upstream_timeout_ms(1000);
    // The backlog takes the connection, and nothing ever answers the handshake.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap().to_string();
    refused(RedisProxy { mode: checked(&addr) }, "redis", "REDIS_URL", b"").await;
    // TEST-NET-1 has no hosts: a firewall drops the connect, or the OS refuses it at once.
    refused(RedisProxy { mode: plain("192.0.2.1:6379") }, "redis", "REDIS_URL", b"").await;
}
