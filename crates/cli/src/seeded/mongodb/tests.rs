use serde_json::json;

use super::*;

/// A capture whose target read one document of `shop.items`.
fn capture() -> Capture {
    let outcome = json!({"status": 200, "headers": [], "body": {"encoding": "empty"},
        "body_digest": "sha256:0", "error": null});
    let statement = json!({"collection": "items", "db": "shop", "op": "find"}).to_string();
    let reply = json!({"cursor": {"firstBatch": [{"_id": 1, "name": "mug", "$keys": ["_id", "name"]}],
        "id": {"$numberLong": "0"}, "ns": "shop.items"}, "ok": 1});
    let find = json!({"seq": 0, "kind": "database", "call_key": "k", "end": "result",
        "call": {"system": "mongodb", "sql": statement, "params": [{"find": "items", "filter": {}}]},
        "result": {"ok": {"reply": reply}}});
    let operation = |id: &str, kind: &str, effects: serde_json::Value| {
        json!({"id": id, "name": id, "parent": null, "kind": kind, "input": {},
            "effects": effects, "outcome": outcome})
    };
    serde_json::from_value(json!({"format": 2, "id": "f-1", "label": "failure",
        "revision": "abcdef0", "runtime": "test", "sdk_version": "0", "request_id": null,
        "captured_at_ms": 0, "replayability": {"state": "complete"},
        "startup": operation("startup", "startup", json!([])), "prefix": [],
        "target": operation("h1", "task", json!([find])), "expected": outcome, "children": [],
        "ported": null}))
    .unwrap()
}

/// A local `mongod` starts as a replica set primary, keeps the indexes that
/// migrate made, seeds the recorded document, and each reset empties the
/// data but keeps the indexes.
#[test]
fn a_local_mongod_seeds_and_resets() {
    let Ok(bin) = std::env::var("REPROIT_TEST_MONGODB_BIN") else {
        eprintln!("skipped: set REPROIT_TEST_MONGODB_BIN to a directory with mongod and mongosh");
        return;
    };
    let seeded = config::Seeded {
        mongodb: Some(bin.into()),
        ..config::Seeded::default()
    };
    let mut mongo = Mongo::start(&capture(), &seeded, None, false).unwrap();
    let items = "db.getSiblingDB('shop').items";
    mongo
        .script(&format!(
            "{items}.createIndex({{ name: 1 }}, {{ unique: true }});"
        ))
        .unwrap();
    mongo.keep_schema().unwrap();
    mongo.reset().unwrap();
    mongo.seed().unwrap();
    mongo.alive().unwrap();
    let found = mongo.script(&format!(
        "print(EJSON.stringify({items}.find().toArray()));"
    ));
    assert_eq!(found.unwrap().trim(), r#"[{"_id":1,"name":"mug"}]"#);
    mongo.reset().unwrap();
    let count = format!("print({items}.countDocuments(), {items}.getIndexes().length);");
    assert_eq!(mongo.script(&count).unwrap().trim(), "0 2");
    let Address::Unix(socket) = mongo.address() else {
        panic!("a local mongod listens on a Unix socket");
    };
    let url = url(&Local::Unix(socket.clone()));
    assert!(url.starts_with("mongodb://%2F"), "{url}");
}

#[test]
fn the_machine_directory_must_be_absolute() {
    let seeded = config::Seeded::default();
    let error = Mongo::start(&capture(), &seeded, Some("bin".into()), false)
        .err()
        .unwrap();
    assert!(error.to_string().starts_with(ENV_MONGODB_BIN), "{error}");
}

/// Trial 18: on Docker Desktop for macOS (Linux 7.0.12), `mongo:8` ends at
/// once with this fatal line, and seeded replay waited 60 s for nothing.
#[test]
fn the_fatal_message_of_a_mongod_log_is_found() {
    let message = "MongoDB cannot start: Linux kernel versions 6.19.0 through 7.0.13 have a \
                   known incompatibility with this version of MongoDB.";
    let log = format!(
        "not json\n{}\n{}\n",
        json!({"s": "I", "msg": "starting"}),
        json!({"s": "F", "c": "CONTROL", "msg": message})
    );
    assert_eq!(fatal(&log).as_deref(), Some(message));
    assert_eq!(fatal("{\"s\": \"I\", \"msg\": \"ok\"}"), None);
}

/// With Docker, a container server becomes the primary on this machine:
/// the next image when the first one ends at once.
#[test]
fn a_container_server_starts_on_this_machine() {
    let docker = Command::new("docker").args(["info"]).output();
    if !docker.is_ok_and(|out| out.status.success()) {
        eprintln!("skipped: Docker does not run");
        return;
    }
    let mongo = Mongo::start(&capture(), &config::Seeded::default(), None, true);
    let mongo = mongo.unwrap();
    mongo.reset().unwrap();
    mongo.seed().unwrap();
    mongo.alive().unwrap();
    // Docker Desktop and a rootless daemon: the port of the image that started.
    let route = super::super::reach::container_tool(true)
        .ok()
        .map(|daemon| daemon.route);
    if route == Some(Route::Publish) {
        let address = mongo.address();
        assert!(
            matches!(address, Address::Tcp(at) if at.starts_with("127.0.0.1:")),
            "{address:?}"
        );
    }
}

/// An `OP_MSG` `hello` to `admin`, and whether the reply is an `OP_MSG`.
fn hello(stream: &mut (impl std::io::Read + std::io::Write)) -> bool {
    let mut document = vec![0x10];
    document.extend(b"hello\0\x01\0\0\0\x02$db\0\x06\0\0\0admin\0\0");
    let size = u32::try_from(document.len() + 4).unwrap().to_le_bytes();
    let mut message = Vec::from(size);
    message.extend(document);
    let length = u32::try_from(message.len() + 21).unwrap().to_le_bytes();
    let mut frame = Vec::from(length);
    frame.extend([1, 0, 0, 0, 0, 0, 0, 0]);
    frame.extend(2013_u32.to_le_bytes());
    frame.extend([0, 0, 0, 0, 0]);
    frame.extend(message);
    stream.write_all(&frame).unwrap();
    let mut header = [0_u8; 16];
    stream.read_exact(&mut header).unwrap();
    header[12..16] == 2013_u32.to_le_bytes()
}

/// Decision 340: on the `Exec` route of a remote endpoint, the CLI reaches
/// MongoDB only through a relay in its container, also from the loopback
/// port of `[seeded] migrate`. A local daemon on that route proves it.
#[test]
fn a_container_server_answers_through_a_relay() {
    let Ok(mut daemon) = super::super::reach::container_tool(true) else {
        eprintln!("skipped: no Docker or Podman");
        return;
    };
    daemon.route = Route::Exec;
    let mongo = first_ready(&daemon, false).unwrap();
    let Address::Exec(exec) = mongo.address() else {
        panic!("a relay, not {:?}", mongo.address());
    };
    exec.probe(super::super::reach::REACH_TIMEOUT).unwrap();
    mongo.seed().unwrap();
    let fault = reproit_engine::bridge::Fault::default();
    let mut kept = Vec::new();
    let at = super::super::relay::local(mongo.address(), "MongoDB", &fault, &mut kept);
    let Local::Tcp(at) = at.unwrap() else {
        panic!("a loopback port");
    };
    assert!(url(&Local::Tcp(at.clone())).starts_with("mongodb://127.0.0.1:"));
    let mut stream = std::net::TcpStream::connect(&at).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert!(hello(&mut stream));
    assert_eq!(fault.first(), None);
}

/// Decision 350: with 8 seeded checks at once on a remote engine, `docker
/// exec` gave empty output for some `mongosh` scripts, so `ping` gave
/// nothing. Each check here takes its own shared server, and every script
/// gives its whole answer.
#[test]
fn seeded_checks_at_once_each_get_a_server_and_whole_answers() {
    if super::super::reach::container_tool(true).is_err() {
        eprintln!("skipped: no Docker or Podman");
        return;
    }
    // No more than the pool, so a small engine (8 GB on Docker Desktop) has room.
    let checks = shared::POOL.min(4);
    let names = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..checks)
            .map(|_| {
                scope.spawn(|| {
                    let mongo = Mongo::start(&capture(), &config::Seeded::default(), None, true);
                    let mongo = mongo.unwrap();
                    for _ in 0..10 {
                        mongo.alive().unwrap();
                    }
                    mongo.container.as_ref().unwrap().1.clone()
                })
            })
            .collect();
        let names: Vec<String> = runs.into_iter().map(|run| run.join().unwrap()).collect();
        names
    });
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        checks,
        "two checks at once shared a server: {names:?}"
    );
}
