//! Answers with no recorded bytes, as an authored capture has them: real MySQL and MongoDB
//! drivers against the replay proxies, whose hub only has answers. Setup calls fall back to the
//! neutral replies, so the drivers connect.

use std::sync::{Arc, Mutex};

use mongodb::Client;
use mongodb::bson::{Document, doc};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts};
use reproit_proxy::{
    Attribution, Hub, Mode, MongoProxy, MysqlProxy, RedisProxy, Replayed, Stats, encode_command,
    serve,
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
