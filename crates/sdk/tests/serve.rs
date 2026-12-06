//! Decision 230 (trial 18): `reproit::serve` takes what `axum::serve` takes,
//! a `tokio::net::TcpListener`, and also a `reproit::net::TcpListener` or an
//! address. `roundtrip.rs` records and replays an app that binds a tokio
//! listener.

use std::time::Duration;

use axum::Router;
use axum::routing::get;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DEADLINE: Duration = Duration::from_secs(20);

#[tokio::test]
async fn serve_takes_a_tokio_listener_and_answers_on_it() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let app = Router::new().route("/", get(|| async { "ok" }));
    let server = reproit::serve(listener, app).with_graceful_shutdown(async {
        let _ = stopped.await;
    });
    let server = tokio::spawn(server.into_future());
    let response = tokio::time::timeout(DEADLINE, async {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let request = b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
        stream.write_all(request).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    });
    let response = response.await.expect("the app answers in time");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("ok"), "{response}");
    stop.send(()).unwrap();
    let ended = tokio::time::timeout(DEADLINE, server).await;
    ended.expect("serve ends in time").unwrap().unwrap();
}

/// Each form type-checks. None is awaited, so none binds a socket.
#[tokio::test]
async fn serve_takes_each_address_form() {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
    let app = Router::new;
    let text = String::from("127.0.0.1:0");
    let v4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    let socket = SocketAddr::from(v4);
    let v6 = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0);
    drop(reproit::serve("127.0.0.1:0", app()));
    drop(reproit::serve(&text, app()));
    drop(reproit::serve(text.clone(), app()));
    drop(reproit::serve(("127.0.0.1", 0), app()));
    drop(reproit::serve((text.clone(), 0), app()));
    drop(reproit::serve(socket, app()));
    drop(reproit::serve(v4, app()));
    drop(reproit::serve(v6, app()));
    drop(reproit::serve(
        (IpAddr::from(Ipv4Addr::LOCALHOST), 0),
        app(),
    ));
    drop(reproit::serve((Ipv4Addr::LOCALHOST, 0), app()));
    drop(reproit::serve((Ipv6Addr::LOCALHOST, 0), app()));
    let listener = reproit::net::TcpListener::bind("127.0.0.1:0").await;
    drop(reproit::serve(listener.unwrap(), app()));
}
