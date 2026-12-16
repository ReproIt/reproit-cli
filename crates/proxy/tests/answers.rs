//! Answers with no recorded bytes, as an authored capture has them: real MySQL and MongoDB
//! drivers against the replay proxies, whose hub only has answers. Setup calls fall back to the
//! neutral replies, so the drivers connect.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mongodb::Client;
use mongodb::bson::{Document, doc};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts};
use reproit_proxy::{
    Attribution, HttpMode, HttpProxy, Hub, Mode, MongoProxy, MysqlProxy, PostgresProxy, RedisProxy,
    Replayed, Stats, encode_command, serve,
};
use reproit_record::{Answer, Call, Effect, OpId, Protocol};
use serde_json::json;

/// Answers by a function of the call, and notes every call it had no answer for.
struct AnswerHub {
    answer: fn(&Call) -> Option<serde_json::Value>,
    missed: Mutex<Vec<Call>>,
}

impl Hub for AnswerHub {
    fn attribute(&self, _protocol: Protocol, _tag: Option<&OpId>) -> Attribution {
        Attribution::Dropped
    }

    fn record(&self, _attribution: Attribution, _effect: Effect, _support: bool) {}

    fn replay(&self, call: &Call) -> Option<Replayed> {
        let found = (self.answer)(call).map(|v| Answer::parse(call.protocol(), &v).unwrap());
        if found.is_none() {
            self.missed.lock().unwrap().push(call.clone());
        }
        found.map(Replayed::Answer)
    }

    fn replay_setup(&self, _call: &Call) -> Option<Replayed> {
        None
    }
}

async fn start<P: reproit_proxy::WireProxy>(
    proxy: P,
    answer: fn(&Call) -> Option<serde_json::Value>,
) -> (String, Arc<AnswerHub>) {
    let hub = Arc::new(AnswerHub { answer, missed: Mutex::default() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let dyn_hub: Arc<dyn Hub> = Arc::clone(&hub) as Arc<dyn Hub>;
    tokio::spawn(serve(listener, Arc::new(proxy), dyn_hub, Arc::new(Stats::default())));
    (addr, hub)
}

fn mysql_answer(call: &Call) -> Option<serde_json::Value> {
    let Call::Mysql { sql, params, execute } = call else { return None };
    Some(match (sql.as_str(), *execute) {
        // mysql_async reads these at connect, so an authored capture answers them too.
        ("SELECT @@max_allowed_packet,@@wait_timeout", true) => {
            let columns = ["@@max_allowed_packet", "@@wait_timeout"];
            json!({"columns": columns, "rows": [[67_108_864, 28_800]]})
        }
        ("SELECT id, name FROM t", true) => {
            json!({"columns": ["id", "name"], "rows": [[1, "a"], [2, null]]})
        }
        ("SELECT id, name FROM t WHERE id > ?", false) => json!({"params": 1}),
        ("SELECT id, name FROM t WHERE id > ?", true) if params.len() == 1 => {
            json!({"columns": ["id", "name"], "rows": [[3, null], [4, "d"]]})
        }
        ("INSERT INTO t VALUES (5, 'e')", true) => json!({"affected_rows": 1, "last_insert_id": 5}),
        ("INSERT INTO t VALUES (1, 'a')", true) => {
            json!({"error": {"code": 1062, "message": "Duplicate entry '1'"}})
        }
        _ => return None,
    })
}

type Rows = Vec<(i32, Option<String>)>;

#[tokio::test]
async fn mysql_answers_text_binary_ok_and_error() {
    let (addr, hub) = start(MysqlProxy { mode: Mode::Replay }, mysql_answer).await;
    let url = format!("mysql://root:pw@{addr}/shop?prefer_socket=false");
    let mut conn = Conn::new(Opts::from_url(&url).unwrap()).await.unwrap();
    let text: Rows = conn.query("SELECT id, name FROM t").await.unwrap();
    assert_eq!(text, vec![(1, Some("a".into())), (2, None)]);
    let prepared: Rows = conn.exec("SELECT id, name FROM t WHERE id > ?", (2,)).await.unwrap();
    assert_eq!(prepared, vec![(3, None), (4, Some("d".into()))]);
    conn.query_drop("INSERT INTO t VALUES (5, 'e')").await.unwrap();
    assert_eq!((conn.affected_rows(), conn.last_insert_id()), (1, Some(5)));
    let err = conn.query_drop("INSERT INTO t VALUES (1, 'a')").await.unwrap_err();
    assert!(err.to_string().contains("Duplicate entry '1'"), "{err}");
    assert!(hub.missed.lock().unwrap().is_empty(), "{:?}", hub.missed.lock().unwrap());
}

fn mongo_answer(call: &Call) -> Option<serde_json::Value> {
    let Call::Mongo { command, .. } = call else { return None };
    (command == "find").then(|| {
        let first = [json!({"_id": {"$oid": "65a1b2c3d4e5f60718293a4b"}, "name": "pen", "n": 7})];
        json!({"cursor": {"id": {"$numberLong": "0"}, "ns": "shop.items", "firstBatch": first}})
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn mongo_answers_find_from_extended_json() {
    let (addr, hub) = start(MongoProxy { mode: Mode::Replay }, mongo_answer).await;
    let url = format!("mongodb://{addr}/?directConnection=true&serverSelectionTimeoutMS=5000");
    let client = Client::with_uri_str(url).await.unwrap();
    let items = client.database("shop").collection::<Document>("items");
    let mut cursor = items.find(doc! {"name": "pen"}).await.unwrap();
    assert!(cursor.advance().await.unwrap());
    let found = cursor.deserialize_current().unwrap();
    assert_eq!((found.get_str("name").unwrap(), found.get_i32("n").unwrap()), ("pen", 7));
    assert_eq!(found.get_object_id("_id").unwrap().to_hex(), "65a1b2c3d4e5f60718293a4b");
    assert!(!cursor.advance().await.unwrap());
    assert!(hub.missed.lock().unwrap().is_empty(), "{:?}", hub.missed.lock().unwrap());
}

fn redis_answer(call: &Call) -> Option<serde_json::Value> {
    let Call::Redis { args } = call else { return None };
    let words: Vec<&str> = args.iter().filter_map(reproit_record::Body::as_text).collect();
    match words.as_slice() {
        ["INCR", "visits"] => Some(json!(42)),
        ["DEL", "cart:7"] => Some(json!(0)),
        _ => None,
    }
}

/// Integer answers, as the `create` template writes them for INCR and DEL, reach the client as
/// RESP integers (`:N`), not as bulk strings.
#[tokio::test]
async fn redis_integer_answers_are_resp_integers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (addr, hub) = start(RedisProxy { mode: Mode::Replay }, redis_answer).await;
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    for (args, want) in [(["INCR", "visits"], ":42\r\n"), (["DEL", "cart:7"], ":0\r\n")] {
        let args: Vec<&[u8]> = args.iter().map(|a| a.as_bytes()).collect();
        client.write_all(&encode_command(&args)).await.unwrap();
        let mut got = vec![0; want.len()];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&got), want);
    }
    assert!(hub.missed.lock().unwrap().is_empty(), "{:?}", hub.missed.lock().unwrap());
}

/// Faults close the connection with no reply, so a client's retry or fallback runs at once.
fn fault_answer(call: &Call) -> Option<serde_json::Value> {
    let key = match call {
        Call::Http { url, .. } => url.rsplit('/').next()?.to_owned(),
        Call::Redis { args } => args.get(1)?.as_text()?.to_owned(),
        Call::Mysql { sql, .. } => sql.strip_prefix("SELECT ")?.to_owned(),
        _ => return None,
    };
    Some(match key.as_str() {
        "refused" => json!({"error": "connection_refused"}),
        "slow" => json!({"error": "timeout", "after_ms": 50}),
        "boom" => json!({"error": "disk on fire"}),
        "ok" if matches!(call, Call::Http { .. }) => json!({"status": 200, "body": "fallback"}),
        "ok" => json!("fallback"),
        _ => return None,
    })
}

fn within_a_second(started: Instant) {
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
}

async fn http_get(addr: &str, path: &str) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET http://svc.test/{path} HTTP/1.1\r\nHost: svc.test\r\nConnection: close\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut reply));
    // A reset after the close is a failed call too.
    let _ = read.await.expect("the proxy closes the connection");
    reply
}

#[tokio::test]
async fn http_faults_fail_fast_and_the_fallback_call_works() {
    let proxy =
        HttpProxy { mode: HttpMode::Replay, ca: None, routes: Arc::new([]), upstream_tls: None };
    let (addr, hub) = start(proxy, fault_answer).await;
    let started = Instant::now();
    for path in ["refused", "slow"] {
        assert!(http_get(&addr, path).await.is_empty(), "{path}");
    }
    let fallback = String::from_utf8(http_get(&addr, "ok").await).unwrap();
    assert!(fallback.starts_with("HTTP/1.1 200") && fallback.ends_with("fallback"), "{fallback}");
    within_a_second(started);
    assert!(hub.missed.lock().unwrap().is_empty(), "{:?}", hub.missed.lock().unwrap());
}

#[tokio::test]
async fn redis_faults_close_the_connection_and_error_strings_reply() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (addr, _hub) = start(RedisProxy { mode: Mode::Replay }, fault_answer).await;
    let started = Instant::now();
    for key in ["refused", "slow"] {
        let mut client = tokio::net::TcpStream::connect(&addr).await.unwrap();
        client.write_all(&encode_command(&[b"GET", key.as_bytes()])).await.unwrap();
        let mut got = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut got));
        let _ = read.await.expect("the proxy closes the connection");
        assert!(got.is_empty(), "{key}: {got:?}");
    }
    within_a_second(started);
    // The fallback path: a new connection gets a normal reply, and a message is an error frame.
    let mut client = tokio::net::TcpStream::connect(&addr).await.unwrap();
    for (key, want) in [("boom", "-disk on fire\r\n"), ("ok", "$8\r\nfallback\r\n")] {
        client.write_all(&encode_command(&[b"GET", key.as_bytes()])).await.unwrap();
        let mut got = vec![0; want.len()];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&got), want);
    }
}

#[tokio::test]
async fn mysql_faults_fail_the_driver_fast_and_error_strings_are_server_errors() {
    let (addr, _hub) = start(MysqlProxy { mode: Mode::Replay }, mysql_answer_with_faults).await;
    let url = format!("mysql://root:pw@{addr}/shop?prefer_socket=false");
    let started = Instant::now();
    for sql in ["SELECT refused", "SELECT slow"] {
        let mut conn = Conn::new(Opts::from_url(&url).unwrap()).await.unwrap();
        // A closed connection is no server error: the driver sees no reply at all.
        let err = conn.query_drop(sql).await.unwrap_err();
        assert!(!matches!(err, mysql_async::Error::Server(_)), "{sql}: {err}");
    }
    within_a_second(started);
    let mut conn = Conn::new(Opts::from_url(&url).unwrap()).await.unwrap();
    let err = conn.query_drop("SELECT boom").await.unwrap_err();
    assert!(err.to_string().contains("1105") && err.to_string().contains("disk on fire"), "{err}");
    conn.query_drop("SELECT 1").await.unwrap();
}

fn mysql_answer_with_faults(call: &Call) -> Option<serde_json::Value> {
    let Call::Mysql { sql, .. } = call else { return None };
    match sql.as_str() {
        "SELECT 1" => Some(json!({"columns": ["1"], "rows": [[1]]})),
        _ => mysql_answer(call).or_else(|| fault_answer(call)),
    }
}

fn pg_fault(call: &Call) -> Option<serde_json::Value> {
    matches!(call, Call::Postgres { steps } if !steps.is_empty())
        .then(|| json!({"error": "timeout"}))
}

#[tokio::test]
async fn postgres_fault_closes_the_connection_after_the_startup() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (addr, _hub) = start(PostgresProxy { mode: Mode::Replay }, pg_fault).await;
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = [&196_608u32.to_be_bytes()[..], b"user\0app\0\0"].concat();
    let startup = [&(u32::try_from(body.len() + 4).unwrap()).to_be_bytes()[..], &body].concat();
    client.write_all(&startup).await.unwrap();
    let mut got = Vec::new();
    // The startup reply ends with ReadyForQuery.
    while !got.ends_with(&[b'Z', 0, 0, 0, 5, b'I']) {
        let mut chunk = [0; 512];
        let n = client.read(&mut chunk).await.unwrap();
        assert!(n > 0, "closed in the startup");
        got.extend(&chunk[..n]);
    }
    let query = [&b"Q\0\0\0\x0dSELECT 1\0"[..]].concat();
    client.write_all(&query).await.unwrap();
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut rest));
    let _ = read.await.expect("the proxy closes the connection");
    assert!(rest.is_empty(), "{rest:?}");
}

fn mongo_fault(call: &Call) -> Option<serde_json::Value> {
    let Call::Mongo { command, .. } = call else { return None };
    match command.as_str() {
        "find" => Some(json!({"error": "connection_refused"})),
        "insert" => Some(json!({"error": "disk on fire"})),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mongo_faults_fail_the_driver_fast_and_error_strings_are_command_errors() {
    let (addr, _hub) = start(MongoProxy { mode: Mode::Replay }, mongo_fault).await;
    let url = format!("mongodb://{addr}/?directConnection=true&serverSelectionTimeoutMS=5000");
    let items = Client::with_uri_str(url).await.unwrap().database("shop");
    let items = items.collection::<Document>("items");
    let started = Instant::now();
    // The driver retries the read once. The fault answers the retry too, so the error comes fast.
    let err = items.find(doc! {}).await.unwrap_err();
    assert!(matches!(*err.kind, mongodb::error::ErrorKind::Io(_)), "{err}");
    within_a_second(started);
    let err = items.insert_one(doc! {"name": "pen"}).await.unwrap_err();
    let mongodb::error::ErrorKind::Command(command) = *err.kind else { panic!("{err}") };
    assert_eq!((command.code, command.message.as_str()), (1, "disk on fire"));
}
