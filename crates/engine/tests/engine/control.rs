use std::collections::BTreeMap;
use std::sync::Arc;

use reproit_engine::{Cipher, Control, Recorder, Redactor, Replayer, Sink, Store, serve_control};
use reproit_record::Limits;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::common::{capture, temp_dir};

const START: &str = r#"{"id":2,"t":"start","op":"op1","req":{"method":"GET","target":"/x?a=1","headers":[["host","a"]],"body":{"text":""}}}"#;
const END: &str = r#"{"id":3,"t":"end","op":"op1","outcome":{"status":500,"error":{"kind":"TypeError","message":"m","frame":"server.js:22"}},"ticks":{}}"#;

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
    let store = Arc::new(Store::new(Sink::Local { dir: temp_dir("ctl") }, Cipher::generate()));
    let recorder: Arc<dyn Control> = Recorder::new(store, Redactor::new(&[], &[]), Limits::DEFAULT);
    let cap = capture(vec![], vec![], vec![]);
    let ticks = serde_json::to_value(&cap.ticks).unwrap();
    let replayer: Arc<dyn Control> = Replayer::new(cap, BTreeMap::new());
    let hello = br#"{"id":1,"t":"hello","sdk":"node","version":"0.2.0"}"#;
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
        ("line over 8 MiB", &recorder, &too_long, json!({"id":0,"t":"error"})),
    ];
    let mut conns = [serve(Arc::clone(&recorder)).await, serve(Arc::clone(&replayer)).await];
    for (name, control, line, want) in cases {
        let conn = &mut conns[usize::from(Arc::ptr_eq(control, &replayer))];
        assert_eq!(exchange(conn, line).await, want, "{name}");
    }
    // The connection still works after the oversized line.
    assert_eq!(exchange(&mut conns[0], hello).await["t"], "hello");
}
