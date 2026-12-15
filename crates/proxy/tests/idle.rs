//! A connection that goes silent is closed on both sides, so half-open peers free their sockets.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, start};
use reproit_proxy::{Mode, RedisProxy, set_idle_timeout_ms};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const BOUND: Duration = Duration::from_secs(5);

#[tokio::test]
async fn silent_connection_is_closed_on_both_sides() {
    set_idle_timeout_ms(200);
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap().to_string();
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: upstream_addr, tls: None };
    let (addr, _) = start(RedisProxy { mode }, &hub).await;

    let mut client = TcpStream::connect(addr).await.unwrap();
    let (mut server_side, _) = upstream.accept().await.unwrap();
    // Neither peer sends a byte. Each must see end of stream, not hang.
    let mut buf = [0u8; 1];
    let from_client = timeout(BOUND, client.read(&mut buf)).await.expect("client side stayed open");
    assert_eq!(from_client.unwrap(), 0);
    let from_server =
        timeout(BOUND, server_side.read(&mut buf)).await.expect("upstream stayed open");
    assert_eq!(from_server.unwrap(), 0);
}
