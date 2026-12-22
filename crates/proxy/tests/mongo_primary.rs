//! The `hello` probe of `mongo_primary`: through TLS, and against a host that is not MongoDB.

mod common;

use common::TestCa;
use reproit_proxy::mongo_wire::{Header, OP_MSG, encode_op_msg};
use reproit_proxy::{MongoRole, ProxyError, UpstreamTls, mongo_primary};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The probe checks the server certificate, and reads the role through TLS.
#[tokio::test]
async fn probe_through_tls() {
    let ca = TestCa::new("127.0.0.1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let acceptor = ca.acceptor();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let Ok(mut socket) = acceptor.accept(socket).await else { continue };
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            let doc = bson::rawdoc! {"isWritablePrimary": false, "primary": "a:1", "ok": 1.0};
            let head = Header { request_id: 1, response_to: 1, op_code: OP_MSG };
            let reply = encode_op_msg(head, 0, doc.as_bytes(), &[]);
            socket.write_all(&reply).await.unwrap();
            socket.flush().await.unwrap();
        }
    });
    let trusted = UpstreamTls::new("127.0.0.1", Some(ca.pem.as_bytes())).unwrap();
    let role = mongo_primary(&addr, Some(&trusted)).await.unwrap();
    assert_eq!(role, MongoRole { writable: false, primary: Some("a:1".into()) });
    let other = TestCa::new("127.0.0.1");
    let untrusted = UpstreamTls::new("127.0.0.1", Some(other.pem.as_bytes())).unwrap();
    assert!(mongo_primary(&addr, Some(&untrusted)).await.is_err());
}

/// A closed connection and a reply that is not MongoDB are errors, not a panic or a hang.
#[tokio::test]
async fn a_host_that_is_not_mongo_is_an_error() {
    for reply in [&b""[..], b"HTTP/1.1 400 Bad Request\r\n\r\n", &[255; 32]] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.write_all(reply).await.unwrap();
        });
        let err = mongo_primary(&addr, None).await.unwrap_err();
        assert!(!matches!(err, ProxyError::Timeout), "{err}");
    }
}
