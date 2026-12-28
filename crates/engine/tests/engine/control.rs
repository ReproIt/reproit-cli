use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use reproit_engine::{Control, RecordStats, Replayer, serve_control};
use reproit_proxy::Hub;
use reproit_record::{CaptureStatus, Kind, Outcome, Protocol};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::common::{capture, local_store, op, pg, recorder_over, redis};

const START: &str = r#"{"id":2,"t":"start","op":"op1","req":{"method":"GET","target":"/x?a=1","headers":[["host","a"]],"body":{"text":""}}}"#;
const END: &str = r#"{"id":3,"t":"end","op":"op1","outcome":{"status":500,"error":{"kind":"TypeError","message":"m","frame":"server.js:22"}},"ticks":{}}"#;

const SKIP: &[u8] = br#"{"id":4,"t":"skip","op":"op2","target":"/x","reason":"unreadable"}"#;

type Shared = Arc<dyn Control>;

async fn serve(control: Arc<dyn Control>) -> BufReader<TcpStream> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve_control(listener, control));
    BufReader::new(TcpStream::connect(addr).await.unwrap())
}

/// Sends one line and reads the reply. `message` is dropped, as its text is not part of the contract.
async fn exchange(conn: &mut BufReader<TcpStream>, line: &[u8]) -> Value {
    conn.get_mut().write_all(line).await.unwrap();
    conn.get_mut().write_all(b"\n").await.unwrap();
    let mut reply = String::new();
    conn.read_line(&mut reply).await.unwrap();
    let mut value: Value = serde_json::from_str(&reply).unwrap();
    if let Some(map) = value.as_object_mut() {
        map.remove("message");
    }
    value
}

#[tokio::test]
async fn ndjson_frames_get_replies_with_their_ids() {
    let recorder: Arc<dyn Control> = recorder_over(&local_store("ctl"));
    let cap = capture(vec![], vec![], vec![]);
    let ticks = serde_json::to_value(&cap.ticks).unwrap();
    let replayer: Arc<dyn Control> = Replayer::new(cap, BTreeMap::new());
    let hello = br#"{"id":1,"t":"hello","sdk":"node","version":"0.1.0"}"#;
    let too_long = vec![b'x'; 8 * 1024 * 1024 + 1];
    let cases: Vec<(&str, &Shared, &[u8], Value)> = vec![
        ("record hello", &recorder, hello, json!({"id":1,"t":"hello","mode":"record"})),
        ("record start", &recorder, START.as_bytes(), json!({"id":2,"t":"ok"})),
        ("record end", &recorder, END.as_bytes(), json!({"id":3,"t":"ok"})),
        ("replay hello", &replayer, hello, json!({"id":1,"t":"hello","mode":"replay"})),
        ("replay start", &replayer, START.as_bytes(), json!({"id":2,"t":"ticks","ticks":ticks})),
        ("replay end", &replayer, END.as_bytes(), json!({"id":3,"t":"ok"})),
        ("not JSON", &recorder, b"{nope", json!({"id":0,"t":"error"})),
        (
            "unknown type keeps id",
            &recorder,
            br#"{"id":7,"t":"bogus"}"#,
            json!({"id":7,"t":"error"}),
        ),
        (
            "bad op id keeps id",
            &replayer,
            br#"{"id":9,"t":"end","op":"a b","outcome":{"status":500,"error":null}}"#,
            json!({"id":9,"t":"error"}),
        ),
        ("record skip", &recorder, SKIP, json!({"id":4,"t":"ok"})),
        ("replay skip", &replayer, SKIP, json!({"id":4,"t":"error"})),
        ("line over 8 MiB", &recorder, &too_long, json!({"id":0,"t":"error"})),
    ];
    let mut conns = [serve(Arc::clone(&recorder)).await, serve(Arc::clone(&replayer)).await];
    for (name, control, line, want) in cases {
        let conn = &mut conns[usize::from(Arc::ptr_eq(control, &replayer))];
        assert_eq!(exchange(conn, line).await, want, "{name}");
    }
    // The connection still works after the oversized line.
    assert_eq!(exchange(&mut conns[0], hello).await["t"], "hello");
    // A bad op ID and a NUL in the target are refused with the frame ID.
    for bad in [START.replace("op1", "a b"), START.replace("/x?a=1", "/x\\u0000")] {
        assert_eq!(exchange(&mut conns[0], bad.as_bytes()).await, json!({"id":2,"t":"error"}));
    }
}

fn frame(t: &str, op: &str) -> Vec<u8> {
    let tail = match t {
        "start" => r#""req":{"method":"GET","target":"/x","headers":[],"body":{"text":""}}"#,
        _ => r#""outcome":{"status":200,"error":null}"#,
    };
    format!(r#"{{"id":1,"t":"{t}","op":"{op}",{tail}}}"#).into_bytes()
}

#[tokio::test]
async fn a_closed_connection_turns_its_open_ops_into_crash_captures() {
    let store = local_store("crash");
    let recorder = recorder_over(&store);
    // "open" keeps one tagged call and is open at EOF. "done" ended, so it is no crash.
    let mut conn = serve(recorder.clone()).await;
    for line in [frame("start", "open"), frame("start", "done"), frame("end", "done")] {
        assert_eq!(exchange(&mut conn, &line).await["t"], "ok");
    }
    let to = recorder.attribute(Protocol::Postgres, Some(&op("open")));
    recorder.record(to, pg("SELECT 1", "x"), false);
    drop(conn);
    recorder.settle(Duration::from_secs(5)).await;
    // An untagged call with two ops in flight makes both ambiguous, also after a crash.
    let mut conn = serve(recorder.clone()).await;
    for line in [frame("start", "a"), frame("start", "b")] {
        exchange(&mut conn, &line).await;
    }
    recorder.attribute(Protocol::Redis, None);
    drop(conn);
    recorder.settle(Duration::from_secs(5)).await;
    recorder.flush().await;
    let want = RecordStats {
        captures: 1,
        dropped_ambiguous: 2,
        ops_started: 4,
        crashed: 3,
        ambiguous_by_protocol: [(Protocol::Redis, 1)].into(),
        ..RecordStats::default()
    };
    assert_eq!(recorder.stats(), want);
    let saved = store.load(&store.list().await.unwrap()[0]).await.unwrap();
    assert_eq!((saved.op_id, saved.status), (op("open"), CaptureStatus::ProcessCrashed));
    assert_eq!((saved.outcome, saved.effects.len()), (Outcome::process_crashed(), 1));
}

/// A call on the wire when the app dies still gets its reply from the server. The crash capture
/// waits for it, so the request's last call is in the capture.
#[tokio::test]
async fn a_crash_capture_waits_for_a_reply_still_on_the_wire() {
    let store = local_store("late");
    let recorder = recorder_over(&store);
    let mut conn = serve(recorder.clone()).await;
    exchange(&mut conn, &frame("start", "late")).await;
    let to = recorder.attribute(Protocol::Postgres, Some(&op("late")));
    drop(conn);
    tokio::time::sleep(Duration::from_millis(200)).await;
    recorder.record(to, pg("SELECT 2", "y"), false);
    recorder.settle(Duration::from_secs(5)).await;
    recorder.flush().await;
    let saved = store.load(&store.list().await.unwrap()[0]).await.unwrap();
    assert_eq!((saved.status, saved.effects.len()), (CaptureStatus::ProcessCrashed, 1));
}

/// An app that SIGTERM ends right after its last answers has sent every `end`, but has not
/// read the replies. A failed reply write must not make the server drop the later ends.
#[tokio::test]
async fn an_app_that_exits_with_unread_replies_loses_no_end() {
    let recorder = recorder_over(&local_store("exit"));
    let mut conn = serve(recorder.clone()).await;
    let ids: Vec<String> = (0..50).map(|i| format!("op{i}")).collect();
    for id in &ids {
        assert_eq!(exchange(&mut conn, &frame("start", id)).await["t"], "ok");
    }
    let ends: String = ids.iter().map(|id| END.replace("op1", id) + "\n").collect();
    recorder.stopping();
    conn.get_mut().write_all(ends.as_bytes()).await.unwrap();
    // The socket closes before the server reads the first end, so its replies meet a dead peer.
    drop(conn);
    recorder.settle(Duration::from_secs(5)).await;
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.dropped_at_stop, stats.crashed), (50, 0, 0));
}

/// A 200 on `route` with a JSON response, as a shim sends it when it was asked to capture.
fn ok_frames(op: &str, route: &str) -> [Vec<u8>; 2] {
    let req =
        format!(r#""req":{{"method":"GET","target":"{route}","headers":[],"body":{{"text":""}}}}"#);
    let response = r#"{"status":200,"headers":[["content-type","application/json"]],"body":{"text":"{\"n\":1}"}}"#;
    [
        format!(r#"{{"id":1,"t":"start","op":"{op}",{req}}}"#).into_bytes(),
        format!(r#"{{"id":2,"t":"end","op":"{op}","outcome":{{"status":200,"error":null,"response":{response}}},"ticks":{{}}}}"#).into_bytes(),
    ]
}

#[tokio::test]
async fn sampled_success_over_the_socket_writes_one_capture_per_route() {
    for (secs, want) in [(0, 0), (60, 2)] {
        let store = local_store("ok");
        let recorder = recorder_over(&store);
        recorder.set_sample_success(Duration::from_secs(secs));
        let mut conn = serve(recorder.clone()).await;
        let asked = json!({"id":1,"t":"ok","capture_response":true});
        for i in 0..50 {
            let [start, end] = ok_frames(&format!("a{i}"), "/orders");
            let reply = exchange(&mut conn, &start).await;
            assert_eq!(reply == asked, secs > 0 && i == 0, "{secs} {i} {reply}");
            assert_eq!(exchange(&mut conn, &end).await["t"], "ok");
        }
        let [start, end] = ok_frames("b", "/carts");
        assert_eq!(exchange(&mut conn, &start).await == asked, secs > 0);
        exchange(&mut conn, &end).await;
        if secs == 0 {
            assert_eq!(exchange(&mut conn, &start).await, json!({"id":1,"t":"ok"}));
        }
        recorder.flush().await;
        let ids = store.list().await.unwrap();
        assert_eq!(ids.len(), want, "cooldown {secs}");
        for id in ids {
            let saved = store.load(&id).await.unwrap();
            let body = saved.outcome.response.unwrap().body;
            assert_eq!((saved.kind, body.as_text()), (Kind::Success, Some(r#"{"n":1}"#)));
        }
    }
}

/// A frame that nests deeper than `serde_json` reads is refused, but never without a trace: the
/// reply has its ID, it counts, and its op takes no call of a later request.
#[tokio::test]
async fn a_refused_end_is_counted_and_its_op_leaves_the_flight() {
    let recorder = recorder_over(&local_store("refused"));
    let mut conn = serve(recorder.clone()).await;
    exchange(&mut conn, &frame("start", "deep")).await;
    let nested = format!("{}0{}", "[".repeat(100_000), "]".repeat(100_000));
    let end = format!(
        r#"{{"id":8,"t":"end","op":"deep","outcome":{{"status":500,"error":null}},"ticks":{{"values":{{"v":[{nested}]}}}}}}"#
    );
    assert_eq!(exchange(&mut conn, end.as_bytes()).await, json!({"id":8,"t":"error"}));
    assert_eq!(exchange(&mut conn, b"{nope").await, json!({"id":0,"t":"error"}));
    exchange(&mut conn, &frame("start", "next")).await;
    let to = recorder.attribute(Protocol::Redis, None);
    recorder.record(to, redis(&["GET", "k"], "v"), false);
    drop(conn);
    recorder.settle(Duration::from_secs(5)).await;
    recorder.flush().await;
    let stats = recorder.stats();
    let got = (stats.bad_frames, stats.dropped_incomplete, stats.dropped_ambiguous);
    assert_eq!(got, (2, 1, 0));
    assert_eq!((stats.crashed, stats.captures), (1, 1), "only the op that never ended");
}
