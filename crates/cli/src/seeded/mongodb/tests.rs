use serde_json::json;

use super::*;

/// A capture whose target read one document of `shop.items`.
fn capture() -> Capture {
    let outcome = json!({"status": 200, "headers": [], "body": {"encoding": "empty"},
        "body_digest": "sha256:0", "error": null});
    let statement = json!({"collection": "items", "db": "shop", "op": "find"}).to_string();
    let reply = json!({"cursor": {"firstBatch": [{"_id": 1, "name": "mug", "$keys": ["_id", "name"]}],
        "id": {"$numberLong": "0"}, "ns": "shop.items"}, "ok": 1});
    let find = json!({"seq": 0, "kind": "database", "call_key": "k",
        "call": {"system": "mongodb", "sql": statement, "params": [{"find": "items", "filter": {}}]},
        "result": {"ok": {"reply": reply}}});
    let operation = |id: &str, kind: &str, effects: serde_json::Value| {
        json!({"id": id, "name": id, "parent": null, "kind": kind, "input": {},
            "effects": effects, "outcome": outcome})
    };
    serde_json::from_value(json!({"format": 1, "id": "f-1", "label": "failure",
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
