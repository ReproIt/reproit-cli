use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
};

use super::{HttpRequest, parse_response, send};

#[test]
fn response_framing_preserves_head_chunks_and_bounds() {
    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 123\r\n\r\n";
    assert!(parse_response(head, "HEAD", 2).unwrap().body.is_empty());
    assert!(parse_response(head, "GET", 123).is_err());
    let chunks = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2;ext=x\r\nok\r\n0\r\n\r\n";
    assert_eq!(parse_response(chunks, "GET", 2).unwrap().body, b"ok");
    assert!(parse_response(chunks, "GET", 1).is_err());
    assert!(parse_response(&chunks[..chunks.len() - 2], "GET", 2).is_err());
    let complete = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    assert_eq!(parse_response(complete, "GET", 2).unwrap().body, b"ok");
    assert!(parse_response(&complete[..complete.len() - 1], "GET", 2).is_err());
}

#[test]
fn slow_response_cannot_reset_the_operation_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).unwrap() > 0);
        for byte in b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok" {
            if socket.write_all(&[*byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    let started = Instant::now();
    let result = send(
        &HttpRequest {
            address,
            body: &[],
            context: None,
            host: "localhost",
            method: "GET",
            parent_operation: None,
            path: "/",
            partial_bytes: None,
            timeout: Duration::from_millis(100),
        },
        4096,
    );
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_millis(600));
    server.join().unwrap();
}

#[test]
fn head_completes_without_waiting_for_connection_close() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 123\r\n\r\n")
            .unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(socket.read(&mut request).unwrap(), 0);
    });
    assert!(super::is_ready(
        address,
        "localhost",
        Duration::from_secs(1),
        2
    ));
    server.join().unwrap();
}
