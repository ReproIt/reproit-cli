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
    let mut mongo = Mongo::start(&capture(), &seeded, None, false)
        .unwrap()
        .unwrap();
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
    assert!(mongo.url().starts_with("mongodb://%2F"), "{}", mongo.url());
}

#[test]
fn a_capture_with_no_mongodb_call_starts_no_server() {
    let mut capture = capture();
    capture.target.effects.clear();
    let seeded = config::Seeded::default();
    assert!(
        Mongo::start(&capture, &seeded, None, true)
            .unwrap()
            .is_none()
    );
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
    let mongo = mongo.unwrap().unwrap();
    mongo.reset().unwrap();
    mongo.seed().unwrap();
    mongo.alive().unwrap();
    // Docker Desktop: the port of the image that started.
    if !cfg!(target_os = "linux") {
        assert!(
            mongo.url().starts_with("mongodb://127.0.0.1:"),
            "{}",
            mongo.url()
        );
    }
}
