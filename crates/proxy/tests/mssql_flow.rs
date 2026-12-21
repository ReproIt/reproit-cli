//! The SQL Server proxy against a fake server and a hand-written client: record, replay,
//! credentials, cancel, and the connections that it must relay without recording.

mod common;
mod mssql_wire;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeHub, start};
use mssql_wire::*;
use reproit_proxy::mssql_codec::{
    ATTENTION, BULK_LOAD, LOGIN7, PRELOGIN, SQL_BATCH, encode_message, mssql_message,
};
use reproit_proxy::mssql_tokens::{DONE_ATTN, done};
use reproit_proxy::{Attribution, Mode, MssqlProxy, Replayed};
use reproit_record::{Answer, Call, MssqlKind};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Client {
    async fn connect(addr: std::net::SocketAddr) -> Self {
        Self { stream: TcpStream::connect(addr).await.unwrap(), buf: Vec::new() }
    }

    async fn send(&mut self, kind: u8, payload: &[u8]) {
        self.stream.write_all(&encode_message(kind, payload, 4096, 0)).await.unwrap();
    }

    /// Reads one message, or `None` when the proxy closed the connection.
    async fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some((msg, used)) = mssql_message(&self.buf).unwrap() {
                self.buf.drain(..used);
                return Some(msg.payload);
            }
            let mut chunk = [0u8; 4096];
            let read = tokio::time::timeout(Duration::from_secs(5), self.stream.read(&mut chunk));
            match read.await.expect("the proxy answers") {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    async fn login(&mut self, user: &str, password: &str) {
        self.send(PRELOGIN, &prelogin_payload()).await;
        let pre = self.next().await.unwrap();
        let pre = reproit_proxy::mssql_codec::Prelogin::parse(&pre).unwrap();
        assert_eq!((pre.encryption(), pre.wants_mars()), (Some(2), false));
        self.send(LOGIN7, &login7(user, password, "shop", |_| {})).await;
        let reply = self.next().await.unwrap();
        assert!(reply.contains(&0xAD), "LOGINACK");
    }
}

fn prelogin_payload() -> Vec<u8> {
    mssql_message(&prelogin(0, 0)).unwrap().unwrap().0.payload
}

fn tokens_for(sql_marker: &str) -> Vec<u8> {
    [&sql_marker.as_bytes()[..1], &done(0x10, 0xC1, 1)].concat()
}

#[tokio::test]
async fn record_then_replay_with_no_server_and_no_credentials_in_the_capture() {
    let (addr, seen, _server) = fake_server(|_, payload| {
        // The reply depends on what the server saw, so a leaked tag would show in the call.
        assert!(!String::from_utf8_lossy(payload).contains("reproit"));
        tokens_for("A")
    })
    .await;
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: addr, tls: None };
    let (proxy, stats) = start(MssqlProxy { mode }, &hub).await;
    let mut client = Client::connect(proxy).await;
    client.login("sa-user", "Sup3r-secret").await;
    let tagged = "/*reproit:op1*/ SELECT 1";
    client.send(SQL_BATCH, &batch_payload(tagged)).await;
    assert_eq!(client.next().await.unwrap(), tokens_for("A"));
    let payload = sp_executesql(
        "/*reproit:op2*/ SELECT @p0",
        "@p0 int",
        &[param("@p0", 0, &[0x26, 4], &int4(5))],
    );
    client.send(reproit_proxy::mssql_codec::RPC, &payload).await;
    assert_eq!(client.next().await.unwrap(), tokens_for("A"));
    client.send(0x0E, &[all_headers(0), vec![5, 0, 0, 0, 0]].concat()).await;
    client.next().await.unwrap();
    drop(client);
    assert_eq!(hub.settled_open_calls().await, 0);

    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.fail_open), (1, 0));
    let effects = hub.effects();
    let json = serde_json::to_string(&effects.iter().map(|e| &e.1).collect::<Vec<_>>()).unwrap();
    for secret in ["sa-user", "Sup3r-secret"] {
        assert!(!json.contains(secret), "{secret} in the capture");
    }
    let obfuscated: Vec<u8> =
        utf16("Sup3r-secret").iter().map(|b| b.rotate_left(4) ^ 0xA5).collect();
    assert!(!seen.lock().unwrap().is_empty());
    assert!(!effects.iter().any(|(_, e, _)| format!("{e:?}").contains(&format!("{obfuscated:?}"))));
    let kinds: Vec<_> = effects
        .iter()
        .map(|(a, e, support)| match &e.call {
            Call::Mssql { kind, sql, .. } => (a.clone(), *kind, sql.clone(), *support),
            other => panic!("{other:?}"),
        })
        .collect();
    let op = |id: &str| Attribution::Op(id.to_owned().try_into().unwrap());
    assert_eq!(kinds[0].1, MssqlKind::Login);
    assert!(kinds[0].3, "login is support");
    assert_eq!(kinds[1], (op("op1"), MssqlKind::Batch, "SELECT 1".into(), false));
    assert_eq!(kinds[2], (op("op2"), MssqlKind::Executesql, "SELECT @p0".into(), false));
    assert_eq!(kinds[3].1, MssqlKind::Transaction);
    // The server saw the statements without the tags (the fake asserts it for each message).

    // Replay: no upstream, recorded bytes and a login for any credentials.
    let replay_hub = FakeHub::replaying(&hub);
    let (proxy, stats) = start(MssqlProxy { mode: Mode::Replay }, &replay_hub).await;
    let mut client = Client::connect(proxy).await;
    client.login("other", "other").await;
    client.send(SQL_BATCH, &batch_payload("SELECT 1")).await;
    assert_eq!(client.next().await.unwrap(), tokens_for("A"));
    client.send(SQL_BATCH, &batch_payload("SELECT 2")).await;
    let diverged = client.next().await.unwrap();
    assert_eq!(diverged[0], 0xAA, "an ERROR token");
    client.send(ATTENTION, &[]).await;
    let ack = client.next().await.unwrap();
    assert_eq!(&ack[..], &done(DONE_ATTN, 0, 0)[..]);
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies), (0, 1));
}

#[tokio::test]
async fn replay_serves_answers_and_faults() {
    let hub = Arc::new(FakeHub::default());
    let select = |sql: &str| Call::Mssql {
        kind: MssqlKind::Batch,
        sql: sql.into(),
        declared: String::new(),
        params: vec![],
    };
    hub.answer(&select("SELECT id"), Replayed::Answer(Answer::MssqlOk { affected_rows: 4 }));
    hub.answer(
        &select("SELECT boom"),
        Replayed::Answer(Answer::MssqlError { number: 2627, message: "dup".into() }),
    );
    let fault = reproit_record::Fault::ConnectionRefused;
    hub.answer(
        &select("SELECT gone"),
        Replayed::Answer(Answer::Fault { protocol: reproit_record::Protocol::Mssql, fault }),
    );
    let (proxy, _) = start(MssqlProxy { mode: Mode::Replay }, &hub).await;
    let mut client = Client::connect(proxy).await;
    client.login("x", "y").await;
    client.send(SQL_BATCH, &batch_payload("SELECT id")).await;
    assert_eq!(client.next().await.unwrap(), done(0x10, 0, 4));
    client.send(SQL_BATCH, &batch_payload("SELECT boom")).await;
    let err = client.next().await.unwrap();
    assert_eq!((err[0], &err[3..7]), (0xAA, &2627u32.to_le_bytes()[..]));
    client.send(SQL_BATCH, &batch_payload("SELECT gone")).await;
    assert_eq!(client.next().await, None, "a fault closes the connection");
}

#[tokio::test]
async fn bulk_load_and_mars_fail_open_in_record_and_close_in_replay() {
    let (addr, seen, _server) = fake_server(|_, _| tokens_for("B")).await;
    let hub = Arc::new(FakeHub::default());
    let mode = Mode::Record { upstream: addr, tls: None };
    let (proxy, stats) = start(MssqlProxy { mode }, &hub).await;
    let mut client = Client::connect(proxy).await;
    client.login("u", "p").await;
    client.send(SQL_BATCH, &batch_payload("SELECT 1")).await;
    client.next().await.unwrap();
    // Bulk load: the proxy stops recording and still relays the bytes.
    client.send(BULK_LOAD, b"rows").await;
    client.send(SQL_BATCH, &batch_payload("SELECT 2")).await;
    for _ in 0..2 {
        assert_eq!(client.next().await.unwrap(), tokens_for("B"));
    }
    let kinds: Vec<u8> = seen.lock().unwrap().iter().map(|(k, _)| *k).collect();
    assert_eq!(&kinds[2..], &[SQL_BATCH, BULK_LOAD, SQL_BATCH]);
    assert_eq!(stats.snapshot().fail_open, 1);
    let recorded = hub.effects().len();
    assert_eq!(recorded, 2, "the login and the first batch only");

    // MARS asked in PRELOGIN: relayed from the first byte, so the server sees it as it was.
    let (addr, seen, _server) = fake_server(|_, _| tokens_for("B")).await;
    let mode = Mode::Record { upstream: addr, tls: None };
    let (proxy, stats) = start(MssqlProxy { mode }, &Arc::new(FakeHub::default())).await;
    let mut client = Client::connect(proxy).await;
    let with_mars = mssql_message(&prelogin(0, 1)).unwrap().unwrap().0.payload;
    client.send(PRELOGIN, &with_mars).await;
    assert!(client.next().await.is_some());
    assert_eq!(seen.lock().unwrap()[0].1, with_mars);
    assert_eq!(stats.snapshot().fail_open, 1);

    // Replay refuses bulk load and SMP with a close.
    let (proxy, _) = start(MssqlProxy { mode: Mode::Replay }, &hub).await;
    for bad in [encode_message(BULK_LOAD, b"x", 4096, 0), vec![0x53, 1, 0, 8, 0, 0, 0, 0]] {
        let mut client = Client::connect(proxy).await;
        client.login("u", "p").await;
        client.stream.write_all(&bad).await.unwrap();
        assert_eq!(client.next().await, None);
    }
}

#[tokio::test]
async fn an_app_that_wants_tls_is_relayed_and_a_cancelled_call_is_not_recorded() {
    // ENCRYPT_ON from the app: the fake server sees the same PRELOGIN.
    let (addr, seen, _s) = fake_server(|_, _| tokens_for("C")).await;
    let mode = Mode::Record { upstream: addr, tls: None };
    let hub = Arc::new(FakeHub::default());
    let (proxy, stats) = start(MssqlProxy { mode }, &hub).await;
    let mut client = Client::connect(proxy).await;
    client.send(PRELOGIN, &mssql_message(&prelogin(1, 0)).unwrap().unwrap().0.payload).await;
    assert!(client.next().await.is_some());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(stats.snapshot().fail_open, 1);

    // A call that the app cancels: the server's reply ends with a DONE that has the attention
    // flag, and the proxy records nothing for the call.
    let (addr, _seen, _s) =
        fake_server(|kind, _| if kind == ATTENTION { vec![] } else { done(DONE_ATTN, 0, 0) }).await;
    let mode = Mode::Record { upstream: addr, tls: None };
    let hub = Arc::new(FakeHub::default());
    let (proxy, _) = start(MssqlProxy { mode }, &hub).await;
    let mut client = Client::connect(proxy).await;
    client.login("u", "p").await;
    client.send(SQL_BATCH, &batch_payload("/*reproit:op9*/ SELECT slow")).await;
    client.send(ATTENTION, &[]).await;
    // The fake answers the batch with the attention DONE, and the attention with an empty
    // message. Read until both arrived, then check what was recorded.
    assert!(client.next().await.is_some());
    assert!(client.next().await.is_some());
    drop(client);
    assert_eq!(hub.settled_open_calls().await, 0);
    let calls: Vec<_> = hub.effects().iter().map(|(_, e, _)| e.call.clone()).collect();
    assert_eq!(calls.len(), 1, "only the login: {calls:?}");
}
