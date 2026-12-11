//! Port and process helpers for the tests that run the test binary as the app.
//!
//! A port that the test picks and frees can be taken by another process
//! before the app binds it. Then the app cannot listen, or the test talks to
//! the other listener. So the app binds port 0 itself and names the port in
//! a file, and the test waits for that file.

// Each test binary uses only some of the helpers.
#![allow(dead_code)]

use std::net::TcpListener;
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

/// The file in the working directory of the app that names its port.
pub const PORT_FILE: &str = "port";

/// A child process that is killed and waited for when the test ends, also on
/// a panic. A child left running keeps the test's output pipes open, so the
/// test runner waits for it.
pub struct Killed(pub Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// How long the test waits for the app to listen.
const LISTEN_LIMIT: Duration = Duration::from_secs(30);

/// App side: binds a free loopback port and names it in `PORT_FILE`. In
/// replay mode the listener binds nothing and the file is not written: the
/// requests come over the replay socket.
pub async fn listen() -> reproit::net::TcpListener {
    let listener = reproit::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap();
    if let Ok(address) = listener.local_addr() {
        announce(address.port());
    }
    listener
}

/// App side: names `port` in `PORT_FILE`. The rename makes the write atomic,
/// so the test never reads a part of the number.
pub fn announce(port: u16) {
    let partial = format!("{PORT_FILE}.tmp");
    std::fs::write(&partial, port.to_string()).unwrap();
    std::fs::rename(&partial, PORT_FILE).unwrap();
}

/// Test side: the port that the app in `dir` names. It stops at once when
/// the app ends first, and after `LISTEN_LIMIT`. It removes the file, so a
/// next start of an app in `dir` names its own port.
pub fn app_port(dir: &Path, app: &mut Child) -> u16 {
    let file = dir.join(PORT_FILE);
    let deadline = Instant::now() + LISTEN_LIMIT;
    loop {
        if let Ok(text) = std::fs::read_to_string(&file) {
            std::fs::remove_file(&file).unwrap();
            return text.parse().unwrap();
        }
        if let Some(status) = app.try_wait().unwrap() {
            panic!("the app ended before it listened: {status}");
        }
        assert!(Instant::now() < deadline, "the app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A loopback port where each connection closes at once, as a server that
/// is down. The listener stays bound until the test process ends, so no
/// other process can take the port.
pub fn down_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            drop(stream);
        }
    });
    port
}

pub mod docker;
