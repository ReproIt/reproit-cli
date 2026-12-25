//! The capture of one request holds no value of another, through the real Postgres proxy and
//! recorder on one pooled connection.

use std::sync::Arc;

use reproit_engine::{Control, Recorder};
use reproit_proxy::{Hub, Mode, PostgresProxy, encode_msg};
use reproit_record::{Body, Call, Capture, Effect, PgStep, Protocol, Reply, Ticks, TraceLink};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use crate::common::{local_store, op, outcome, recorder_over, request};
use crate::incomplete::start;

const MARKER: &str = "marker-of-a";

/// `NotificationResponse` and `NoticeResponse` with the marker.
fn unasked() -> Vec<u8> {
    let notice = format!("SNOTICE\0VNOTICE\0C00000\0M{MARKER}\0\0");
    let notify = [&9u32.to_be_bytes()[..], format!("jobs\0{MARKER}\0").as_bytes()].concat();
    [encode_msg(b'A', &notify), encode_msg(b'N', notice.as_bytes())].concat()
}

/// A server that answers each message that needs a reply. It sends `unasked` on the idle
/// connection when `push` tells it, and a notification in the middle of each reply after that.
async fn server(push: Arc<Notify>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let ready = encode_msg(b'Z', b"I");
        let startup = tcp.read_u32().await.unwrap() as usize;
        tcp.read_exact(&mut vec![0; startup - 4]).await.unwrap();
        let login = [encode_msg(b'R', &[0; 4]), ready.clone()].concat();
        tcp.write_all(&login).await.unwrap();
        let mut pushed = false;
        loop {
            let tag = tokio::select! {
                tag = tcp.read_u8() => tag,
                () = push.notified() => {
                    pushed = true;
                    tcp.write_all(&unasked()).await.unwrap();
                    continue;
                }
            };
            let Ok(tag) = tag else { return };
            let len = tcp.read_u32().await.unwrap() as usize;
            tcp.read_exact(&mut vec![0; len - 4]).await.unwrap();
            let mut reply = match tag {
                b'P' => encode_msg(b'1', b""),
                b'B' => encode_msg(b'2', b""),
                b'E' => encode_msg(b'C', b"SELECT 0\0"),
                b'Q' => encode_msg(b'C', b"SET\0"),
                _ => Vec::new(),
            };
            if pushed && matches!(tag, b'Q' | b'E') {
                reply.splice(0..0, encode_msg(b'A', b"\0\0\0\x09jobs\0marker-of-a\0"));
            }
            if matches!(tag, b'Q' | b'S') {
                reply.extend(&ready);
            }
            tcp.write_all(&reply).await.unwrap();
        }
    });
    addr
}

struct App(TcpStream);

impl App {
    /// Sends `messages` and reads to the `ReadyForQuery`.
    async fn run(&mut self, messages: &[u8]) -> Vec<u8> {
        self.0.write_all(messages).await.unwrap();
        self.read_until(b'Z').await
    }

    async fn query(&mut self, sql: &str) -> Vec<u8> {
        self.run(&encode_msg(b'Q', format!("{sql}\0").as_bytes())).await
    }

    async fn read_until(&mut self, last: u8) -> Vec<u8> {
        let mut all = Vec::new();
        loop {
            let read = tokio::time::timeout(std::time::Duration::from_secs(5), self.0.read_u8());
            let tag = read.await.expect("the app waits for a message").unwrap();
            let len = self.0.read_u32().await.unwrap();
            let mut body = vec![0; len as usize - 4];
            self.0.read_exact(&mut body).await.unwrap();
            all.push(tag);
            all.extend(body);
            if tag == last {
                return all;
            }
        }
    }
}

fn begin(recorder: &Recorder, id: &str) {
    recorder.start(op(id), request(), TraceLink::default());
}

/// The places of `capture` that hold the marker, also inside encoded reply bytes.
fn marked(capture: &Capture) -> Vec<String> {
    let all = capture.boot.iter().chain(&capture.support).chain(&capture.effects);
    let holds = |effect: &&reproit_record::Effect| {
        let wire = match &effect.reply {
            Reply::Postgres { wire } => wire.to_bytes().unwrap(),
            _ => Vec::new(),
        };
        let found = String::from_utf8_lossy(&wire).contains(MARKER);
        found || serde_json::to_string(effect).unwrap().contains(MARKER)
    };
    all.filter(holds).map(|effect| format!("{:?}", effect.call)).collect()
}

#[tokio::test]
async fn a_capture_holds_no_value_of_the_request_before_it() {
    let store = local_store("isolation");
    let recorder = recorder_over(&store);
    let push = Arc::new(Notify::new());
    let mode = Mode::Record { upstream: server(Arc::clone(&push)).await, tls: None };
    let addr = start(PostgresProxy::new(mode), &recorder).await;
    let mut app = App(TcpStream::connect(addr).await.unwrap());
    let startup = b"\0\x03\0\0user\0app\0\0";
    let len = u32::try_from(startup.len() + 4).unwrap();
    app.run(&[&len.to_be_bytes()[..], startup].concat()).await;

    begin(&recorder, "a");
    app.query("SET extra_float_digits = 3").await;
    for sql in [
        format!("SET app.user_email = '{MARKER}'"),
        format!("SET search_path TO \"{MARKER}\""),
        format!("SET application_name = '{MARKER}'"),
        format!("/* x */ SET timezone = 'UTC'; SET LOCAL app.tenant = '{MARKER}'"),
        format!("SELECT set_config('app.tenant', '{MARKER}', false)"),
        format!("BEGIN /*route='{MARKER}'*/"),
        format!("ROLLBACK /*route='{MARKER}'*/"),
    ] {
        app.query(&sql).await;
    }
    // The server answers with the value that the app set.
    app.query("SHOW search_path").await;
    app.query("SHOW ALL").await;
    // `set_config` with its value in the Bind, and a prepare with a value in its SQL.
    let parse = |sql: &str| encode_msg(b'P', format!("\0{sql}\0\0\0").as_bytes());
    let marker = u32::try_from(MARKER.len()).unwrap().to_be_bytes();
    let bind = [&b"\0\0\0\0\0\x01"[..], &marker, MARKER.as_bytes(), &[0, 0]].concat();
    let execute = [encode_msg(b'E', &[0; 5]), encode_msg(b'S', b"")].concat();
    let config = parse("SELECT set_config('app.user', $1, false)");
    app.run(&[config, encode_msg(b'B', &bind), execute].concat()).await;
    let prepare = parse(&format!("SELECT * FROM users WHERE name = '{MARKER}'"));
    app.run(&[prepare, encode_msg(b'S', b"")].concat()).await;
    recorder.end(op("a"), outcome(200), Ticks::default());

    // The server speaks while no request runs, and the app gets that at once.
    push.notify_one();
    let got = app.read_until(b'N').await;
    assert_eq!(String::from_utf8_lossy(&got).matches(MARKER).count(), 2);

    begin(&recorder, "b");
    let got = app.query("/*reproit:b*/ SELECT 1").await;
    assert!(String::from_utf8_lossy(&got).contains(MARKER), "a notification inside a reply");
    recorder.end(op("b"), outcome(500), Ticks::default());
    recorder.flush().await;

    let capture = store.load(&store.list().await.unwrap()[0]).await.unwrap();
    assert_eq!((&capture.op_id, capture.effects.len()), (&op("b"), 1));
    assert_eq!(marked(&capture), Vec::<String>::new());
    let setup = |e: &reproit_record::Effect| format!("{:?}", e.call).contains("extra_float_digits");
    assert!(capture.support.iter().any(setup), "the setup of the warm connection replays");
    let shows = capture.support.iter().any(|e| format!("{:?}", e.call).contains("SHOW"));
    assert!(!shows, "a setting after the app changed it");
}

/// A warm connection prepared the statement for an earlier request. A capture gets that prepare
/// only when its own op runs the same SQL, and then it holds no value that the op does not have.
#[tokio::test]
async fn a_prepare_with_a_literal_goes_only_to_captures_that_run_it() {
    let store = local_store("prepared");
    let recorder = recorder_over(&store);
    let call = |sql: &str, execute| {
        let step = PgStep { sql: sql.to_owned(), execute, ..PgStep::default() };
        Effect::new(
            Call::Postgres { steps: vec![step] },
            Reply::Postgres { wire: Body::Text("Z".to_owned()) },
        )
    };
    let run = |id: &str, effects: Vec<Effect>, status| {
        begin(&recorder, id);
        for effect in effects {
            let to = recorder.attribute(Protocol::Postgres, Some(&op(id)));
            recorder.record(to, effect, false);
        }
        recorder.end(op(id), outcome(status), Ticks::default());
    };
    let sqls = ["SELECT * FROM t LIMIT 7", "SELECT * FROM users WHERE name = 'ann'"];
    run("a", sqls.iter().map(|sql| call(sql, false)).collect(), 200);
    run("b", vec![call(sqls[0], true)], 500);
    recorder.flush().await;
    let capture = store.load(&store.list().await.unwrap()[0]).await.unwrap();
    assert_eq!((capture.op_id, capture.support), (op("b"), vec![call(sqls[0], false)]));
}
