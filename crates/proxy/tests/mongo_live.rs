//! MongoDB proxy with the real Rust driver and a real MongoDB 8.0 server in Docker: record a tagged
//! insert and find, check that the server never saw the tag, replay with no upstream, diverge on
//! a new command, and record through upstream TLS. Without Docker it skips (see
//! `docker_available`).
// The server runs in a Linux Docker container, which the Windows job does not run.
#![cfg(not(windows))]

mod common;

use std::time::{Duration, Instant};

use common::{Container, FakeHub, TestCa, docker, docker_available, start};
use mongodb::Client;
use mongodb::bson::{Bson, Document, doc, rawdoc};
use reproit_proxy::mongo_wire::{OP_QUERY, OP_REPLY, mongo_message, reply_doc};
use reproit_proxy::{Attribution, Mode, MongoProxy, UpstreamTls, mongo_primary};
use reproit_record::Call;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Pinned: newer 8.0 images refuse to start on Linux kernels 6.19 to 7.0.13 (SERVER-121912).
const IMAGE: &str = "mongo:8.0.4";

/// Starts MongoDB (`args`: run options, the image, its arguments) and waits until it listens.
fn start_mongo(args: &[&str]) -> Container {
    let mongo = Container::run(27017, args);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !docker(&["logs", &mongo.id]).contains("Waiting for connections") {
        assert!(Instant::now() < deadline, "mongod did not start");
        std::thread::sleep(Duration::from_millis(200));
    }
    mongo
}

async fn client(addr: impl std::fmt::Display) -> Client {
    let url = format!("mongodb://{addr}/?directConnection=true&serverSelectionTimeoutMS=5000");
    Client::with_uri_str(url).await.unwrap()
}

/// Inserts one document and finds it, both tagged for op `op1`. Returns what find gave.
async fn insert_and_find(app: &Client) -> Vec<Document> {
    let items = app.database("shop").collection::<Document>("items");
    let pen = doc! {"name": "pen", "n": 1};
    items.insert_one(pen).comment(Bson::from("reproit:op1")).await.unwrap();
    let mut cursor = items.find(doc! {"name": "pen"}).comment("/*reproit:op1*/ ").await.unwrap();
    let mut found = Vec::new();
    while cursor.advance().await.unwrap() {
        found.push(cursor.deserialize_current().unwrap());
    }
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn record_then_replay_with_real_mongo() {
    if !docker_available("record_then_replay_with_real_mongo") {
        return;
    }
    let mongo = start_mongo(&[IMAGE]);
    let direct = client(&mongo.addr).await;
    direct.database("shop").run_command(doc! {"profile": 2}).await.unwrap();
    let hub = std::sync::Arc::new(FakeHub::default());
    let record = Mode::Record { upstream: mongo.addr.clone(), tls: None };
    let (addr, stats) = start(MongoProxy { mode: record }, &hub).await;
    let app = client(addr).await;
    let found = insert_and_find(&app).await;
    assert_eq!(found.len(), 1);
    app.shutdown().await;
    let effects = hub.effects();
    let op1 = Attribution::Op("op1".to_owned().try_into().unwrap());
    let op: Vec<&Call> = effects.iter().filter(|e| e.0 == op1).map(|e| &e.1.call).collect();
    assert!(
        matches!(op[..], [Call::Mongo { command: a, .. }, Call::Mongo { command: b, .. }] if a == "insert" && b == "find")
    );
    assert!(
        effects.iter().any(|(_, e, support)| *support && e.key.as_str().starts_with("mongo:hello"))
    );
    assert_eq!(stats.snapshot().fail_open, 0);
    // The server profiler saw both commands and never the tag comment.
    let profile = direct.database("shop").collection::<Document>("system.profile");
    let ops = profile.count_documents(doc! {"ns": "shop.items"}).await.unwrap();
    let tags = profile.count_documents(doc! {"command.comment": {"$exists": true}}).await.unwrap();
    assert_eq!((ops >= 2, tags), (true, 0));
    drop(mongo);

    // Replay: the server is gone, and the driver's new ObjectId still matches the masked key.
    let replay_hub = FakeHub::replaying(&hub);
    let (addr, stats) = start(MongoProxy { mode: Mode::Replay }, &replay_hub).await;
    let app = client(addr).await;
    assert_eq!(insert_and_find(&app).await, found);
    let items = app.database("shop").collection::<Document>("items");
    let err = items.count_documents(doc! {}).await.unwrap_err();
    assert!(err.to_string().contains("reproit replay diverged"), "{err}");
    // A legacy OP_QUERY handshake, as Node.js and Python drivers send it, gets an OP_REPLY.
    let query = rawdoc! {"isMaster": 1, "helloOk": true};
    let body = [&[0; 4][..], b"admin.$cmd\0", &[0; 4], &[255; 4], query.as_bytes()].concat();
    let len = u32::try_from(16 + body.len()).unwrap().to_le_bytes();
    let head = [&len[..], &5i32.to_le_bytes(), &[0; 4], &OP_QUERY.to_le_bytes()].concat();
    let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    socket.write_all(&[head, body].concat()).await.unwrap();
    let mut reply = vec![0; 4];
    socket.read_exact(&mut reply).await.unwrap();
    reply.resize(usize::try_from(u32::from_le_bytes(reply[..4].try_into().unwrap())).unwrap(), 0);
    socket.read_exact(&mut reply[4..]).await.unwrap();
    let (head, _) = mongo_message(&reply).unwrap().unwrap();
    assert_eq!((head.op_code, head.response_to), (OP_REPLY, 5));
    assert_eq!(reply_doc(&reply, OP_REPLY).unwrap().get_f64("ok").ok(), Some(1.0));
    let snap = stats.snapshot();
    assert_eq!((snap.upstream_connects, snap.divergent_replies), (0, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn record_through_upstream_tls() {
    if !docker_available("record_through_upstream_tls") {
        return;
    }
    let ca = TestCa::new("localhost");
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("mongo-tls");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("server.pem"), ca.leaf.pem() + &ca.key.serialize_pem()).unwrap();
    std::fs::write(dir.join("ca.pem"), &ca.pem).unwrap();
    let volume = format!("{}:/certs:ro", dir.display());
    let tls = "--tlsMode requireTLS --tlsCertificateKeyFile /certs/server.pem --tlsCAFile \
        /certs/ca.pem --tlsAllowConnectionsWithoutCertificates";
    let mongo = start_mongo(
        &[&["-v", &volume, IMAGE][..], &tls.split_whitespace().collect::<Vec<_>>()].concat(),
    );
    let tls = UpstreamTls::new("localhost", Some(ca.pem.as_bytes())).unwrap();
    let mode = Mode::Record { upstream: mongo.addr.clone(), tls: Some(std::sync::Arc::new(tls)) };
    let hub = std::sync::Arc::new(FakeHub::default());
    let (addr, stats) = start(MongoProxy { mode }, &hub).await;
    let app = client(addr).await;
    assert_eq!(insert_and_find(&app).await.len(), 1);
    app.shutdown().await;
    let recorded = hub.effects().iter().filter(|(_, _, support)| !support).count();
    let snap = stats.snapshot();
    assert_eq!((recorded, snap.fail_open, snap.upstream_connects > 0), (2, 0, true));
}

/// A real replica set member says that it is the primary and gives its own name.
#[tokio::test(flavor = "multi_thread")]
async fn probe_a_real_replica_set() {
    if !docker_available("probe_a_real_replica_set") {
        return;
    }
    let mongo = start_mongo(&[IMAGE, "--replSet", "rs0", "--bind_ip_all"]);
    let init = "rs.initiate({_id: 'rs0', members: [{_id: 0, host: 'localhost:27017'}]})";
    docker(&["exec", &mongo.id, "mongosh", "--quiet", "--eval", init]);
    let deadline = Instant::now() + Duration::from_secs(60);
    let role = loop {
        let role = mongo_primary(&mongo.addr, None).await.unwrap();
        if role.writable {
            break role;
        }
        assert!(Instant::now() < deadline, "no primary");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(role.primary.as_deref(), Some("localhost:27017"));
}
