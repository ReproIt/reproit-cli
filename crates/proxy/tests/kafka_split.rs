//! A Produce request with the records of several operations: the tags of a record, and the calls
//! that each attribution ends with.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use common::kafka::{batch, header, produce, produce_to, record, tagged};
use common::{FakeHub, exchange, scripted, start};
use reproit_proxy::kafka_codec::{parse_records, with_size};
use reproit_proxy::kafka_produce::{RecordTag, encode_produce_response, record_tag};
use reproit_proxy::{Attribution, KafkaProxy, Mode};
use reproit_record::{OpId, Reply};
use tokio::net::TcpStream;

fn op(id: &str) -> OpId {
    OpId::try_from(id.to_owned()).unwrap()
}

#[test]
fn a_record_names_no_op_one_op_or_a_conflict() {
    let cases: [(&[(&str, &str)], RecordTag); 5] = [
        (&[], RecordTag::Untagged),
        (&[("reproit-op", "none or bad")], RecordTag::Untagged),
        (&[("X-Reproit-Op", "/*reproit:a*/"), ("reproit-op", "a")], RecordTag::Op(op("a"))),
        (&[("reproit-op", "bad one"), ("reproit-op", "b")], RecordTag::Op(op("b"))),
        (
            &[("reproit-op", "a"), ("x-reproit-op", "b")],
            RecordTag::Conflict(vec![op("a"), op("b")]),
        ),
    ];
    for (headers, want) in cases {
        let mut records = Vec::new();
        parse_records(&batch(&[record(None, "v", headers)]), "t", 0, &mut records).unwrap();
        assert_eq!(record_tag(&records[0]), want, "{headers:?}");
    }
}

/// Records `send` against a broker that answers with `reply`, and returns the hub once every
/// attributed call has ended.
async fn recorded(send: &[u8], reply: &[u8]) -> Arc<FakeHub> {
    let (upstream, server) = scripted(vec![(send.to_vec(), reply.to_vec())]).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(KafkaProxy { mode: Mode::Record { upstream, tls: None } }, &hub).await;
    let mut app = TcpStream::connect(addr).await.unwrap();
    assert_eq!(exchange(&mut app, send, reply).await, reply, "the app gets the broker's bytes");
    drop(app);
    server.await.unwrap();
    assert_eq!(hub.settled_open_calls().await, 0, "each attribution ends once");
    hub
}

/// The `FakeHub` gives an untagged call to `Boot`, so no untagged record joins an op here.
#[tokio::test]
async fn a_split_request_ends_each_attribution_once() {
    let records = batch(&[tagged("a", &["a"]), tagged("u", &[]), tagged("b", &["b"])]);
    let send = produce(8, 3, -1, "orders", 0, &records);
    let layout = vec![("orders".to_owned(), vec![0])];
    let reply = encode_produce_response(3, 8, &layout, &[(0, 40)], (0, 0));
    let hub = recorded(&send, &reply).await;
    let effects = hub.effects();
    let got: Vec<_> = effects.iter().map(|(attribution, ..)| attribution.clone()).collect();
    assert_eq!(got, [Attribution::Op(op("a")), Attribution::Op(op("b")), Attribution::Boot]);
    // The base offset is that of the first record of each part: a at 40, b at 42, u at 41.
    for ((_, effect, _), offset) in effects.iter().zip([40, 42, 41]) {
        let want = encode_produce_response(3, 8, &layout, &[(0, offset)], (0, 0));
        assert_eq!(
            effect.reply,
            Reply::Kafka { version: 8, wire: reproit_record::Body::from_bytes(&want) }
        );
    }
    assert_eq!(hub.lost_calls.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn a_conflict_or_a_reply_without_a_partition_loses_the_call() {
    let records = batch(&[tagged("ab", &["a", "b"]), tagged("c", &["c"])]);
    let send = produce(8, 3, -1, "orders", 0, &records);
    let layout = vec![("orders".to_owned(), vec![0])];
    let reply = encode_produce_response(3, 8, &layout, &[(0, 40)], (0, 0));
    let hub = recorded(&send, &reply).await;
    let lost = hub.lost_calls.lock().unwrap().clone();
    assert_eq!(lost, [Attribution::Op(op("a")), Attribution::Op(op("b"))]);
    assert_eq!(hub.effects().len(), 1);

    let parts = [(0, batch(&[tagged("a", &["a"])])), (1, batch(&[tagged("b", &["b"])]))];
    let send = produce_to(8, 3, -1, "orders", &parts);
    let hub = recorded(&send, &reply).await;
    assert_eq!(*hub.lost_calls.lock().unwrap(), [Attribution::Op(op("b"))]);
    assert_eq!(hub.effects()[0].0, Attribution::Op(op("a")));
    assert_eq!(hub.lost.load(Ordering::SeqCst), 0, "the connection is still recorded");
}

/// A request that waits for its reply when the connection ends gives up each of its calls.
#[tokio::test]
async fn a_disconnect_ends_every_call_of_a_split_request() {
    let records = batch(&[tagged("a", &["a"]), tagged("b", &["b"])]);
    let send = produce(8, 3, -1, "orders", 0, &records);
    let ping = with_size(&header(18, 0, 4));
    let both = [send.clone(), ping.clone()].concat();
    let (upstream, server) = scripted(vec![(both.clone(), Vec::new())]).await;
    let hub = Arc::new(FakeHub::default());
    let (addr, _) = start(KafkaProxy { mode: Mode::Record { upstream, tls: None } }, &hub).await;
    let mut app = TcpStream::connect(addr).await.unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut app, &both).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    drop(app);
    server.abort();
    assert_eq!(hub.settled_open_calls().await, 0);
    assert_eq!(hub.effects().len(), 0);
}
