//! `reproit check` with no kept checks, against a Cloud that answers in every way a server or a
//! firewall in front of it can. A key that Cloud refuses must not leave CI green.

use std::fmt;
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};

use reproit_cli::answers::AnswerArgs;
use reproit_cli::check::{self, CheckOpts};
use reproit_cli::commands::Done;
use reproit_cli::project::Project;
use reproit_cli::values::Overrides;

use crate::common::read_head;
use crate::dst::{self, Rng};

/// Cargo sets it for every test, so the suite needs no change of its own environment.
const KEY_ENV: &str = "CARGO_PKG_NAME";
/// Seeds that once found a bug: a refusal with a cut body, with each framing.
const REGRESSIONS: &[u64] = &[2, 20];
/// Over the 8 MiB that the client reads of a reply.
const HUGE: usize = (8 << 20) + 1;

pub struct Reply {
    pub status: u16,
    pub bytes: Vec<u8>,
    /// How many of `bytes` go out before the close.
    pub sent: usize,
    /// How many of `bytes` are the head.
    pub head: usize,
    /// The body is a list of captures, which the client takes as a yes.
    pub list: bool,
    /// `[sink] kind = "cloud"`, else `check --report` with the local sink.
    pub cloud_sink: bool,
    pub markdown: bool,
}

impl fmt::Display for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown = String::from_utf8_lossy(&self.bytes[..self.bytes.len().min(300)]).into_owned();
        let (sent, all) = (self.sent, self.bytes.len());
        write!(f, "{sent} of {all} bytes, cloud sink: {}: {shown:?}", self.cloud_sink)
    }
}

impl Reply {
    fn new(rng: &mut Rng) -> Self {
        let status = *rng.pick(&[200, 200, 401, 401, 402, 403, 403, 404, 429, 500, 503]);
        let body = match rng.below(100) {
            0..40 => b"[]".to_vec(),
            40..60 => br#"{"error":"invalid or missing API key"}"#.to_vec(),
            60..75 => b"<html>403 Forbidden</html>".to_vec(),
            75..85 => vec![0xff; 40],
            85..99 => Vec::new(),
            _ => vec![b'x'; HUGE],
        };
        let mut bytes = format!("HTTP/1.1 {status} X\r\nconnection: close\r\n").into_bytes();
        let framing = rng.below(3);
        bytes.extend(match framing {
            0 => format!("content-length: {}\r\n\r\n", body.len()).into_bytes(),
            1 => b"transfer-encoding: chunked\r\n\r\n".to_vec(),
            _ => b"\r\n".to_vec(),
        });
        let head = bytes.len();
        if framing == 1 && !body.is_empty() {
            bytes.extend(format!("{:x}\r\n", body.len()).bytes());
        }
        bytes.extend(&body);
        if framing == 1 {
            bytes.extend(if body.is_empty() { &b"0\r\n\r\n"[..] } else { b"\r\n0\r\n\r\n" });
        }
        let sent = match rng.below(10) {
            0..6 => bytes.len(),
            6..9 => rng.between(head, bytes.len()),
            _ => rng.below(head),
        };
        // Without framing, a cut list is not JSON, and only the close ends a whole one.
        let list = status == 200 && body == b"[]" && sent == bytes.len();
        let (cloud_sink, markdown) = (rng.chance(70), rng.chance(20));
        Self { status, bytes, sent, head, list, cloud_sink, markdown }
    }

    /// The client got the status, and it says no.
    fn refuses(&self) -> bool {
        self.sent >= self.head && matches!(self.status, 401..=403)
    }
}

/// Runs the real `check` in a new project without kept checks.
pub fn run(reply: &Reply) -> Done {
    let listener = crate::listener();
    let accepted = AtomicBool::new(false);
    let port = listener.local_addr().unwrap().port();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".reproit");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("local.key"), "ab".repeat(32)).unwrap();
    let kind = if reply.cloud_sink { "cloud" } else { "local" };
    let config = format!(
        "[sink]\nkind = \"{kind}\"\ncloud_url = \"http://127.0.0.1:{port}\"\n\
         api_key_env = \"{KEY_ENV}\"\n"
    );
    std::fs::write(dir.join("config.toml"), config).unwrap();
    let project = Project::at(tmp.path().to_path_buf()).unwrap();
    let (report, markdown) = (!reply.cloud_sink, reply.markdown);
    let opts = CheckOpts { report, markdown, ..CheckOpts::default() };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (mut stream, _) = listener.accept().unwrap();
            accepted.store(true, Ordering::SeqCst);
            assert_ne!(read_head(&mut stream), "");
            // The client stops to read a reply that is too large.
            let _ = stream.write_all(&reply.bytes[..reply.sent]);
        });
        let (values, answers) = (Overrides::default(), AnswerArgs::default());
        let done = runtime.block_on(check::check(&project, &[], &values, &answers, opts));
        // Ends `accept` when the client never connected, so that the test fails and does not hang.
        if !accepted.load(Ordering::SeqCst) {
            let _ = TcpStream::connect(("127.0.0.1", port));
        }
        done.unwrap()
    })
}

#[test]
fn a_refused_key_never_exits_0() {
    dst::run("-p reproit-cli --test dst_replay a_refused_key", REGRESSIONS, |rng| {
        let reply = Reply::new(rng);
        let done = run(&reply);
        let shown = format!("{}\n{reply}", done.text);
        if reply.refuses() {
            assert_ne!(done.code, 0, "{shown}");
            assert!(done.text.contains(&format!("refused ({})", reply.status)), "{shown}");
        }
        // Any other failure of Cloud is a warning, so that an outage does not stop CI.
        assert_eq!(done.code, if reply.refuses() { 2 } else { 0 }, "{shown}");
        assert_eq!(done.json["reported"], reply.list, "{shown}");
    });
}
