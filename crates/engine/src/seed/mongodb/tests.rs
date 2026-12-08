use reproit_record::{Effect, OperationId};
use serde_json::json;

use super::*;
use crate::test_support::{capture_with, http_input};

fn call(op: &str, collection: &str, body: Value) -> Call {
    let statement = json!({"collection": collection, "db": "shop", "op": op});
    Call::Database {
        system: System::Mongodb,
        sql: statement.to_string(),
        params: vec![body],
    }
}

#[allow(clippy::needless_pass_by_value)]
fn reply(reply: Value) -> Value {
    json!({"ok": {"reply": reply}})
}

#[allow(clippy::needless_pass_by_value)]
fn batch(first: bool, documents: Value, id: i64) -> Value {
    let name = if first { "firstBatch" } else { "nextBatch" };
    reply(
        json!({"cursor": {name: documents, "id": {"$numberLong": id.to_string()},
        "ns": "shop.orders"}, "ok": {"$numberDouble": "1.0"}}),
    )
}

fn capture(calls: Vec<(Call, Value)>) -> Capture {
    let effects = (calls.into_iter().enumerate())
        .map(|(seq, (call, result))| {
            Effect::unkeyed(u32::try_from(seq).unwrap(), call, result, None)
        })
        .collect();
    capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null)
}

fn live(call: Call, result: Value) -> SeededCall {
    SeededCall {
        operation_id: OperationId::try_from("h1".to_owned()).unwrap(),
        seq: 0,
        call,
        result,
    }
}

#[allow(clippy::needless_pass_by_value)]
fn find(filter: Value) -> Call {
    call(
        "find",
        "orders",
        json!({"find": "orders", "filter": filter, "batchSize": 2}),
    )
}

/// A find and its getMore seed each document once by `_id`, with the first
/// value and in the app's field order, and a later read never replaces it.
#[test]
fn cursor_batches_seed_each_document_by_id_with_the_first_value() {
    let ann = json!({"_id": {"$oid": "65a1b2c3d4e5f6a7b8c9d0e1"}, "zeta": 1, "alpha": 2,
        "$keys": ["_id", "zeta", "alpha"]});
    let later = json!({"_id": {"$oid": "65a1b2c3d4e5f6a7b8c9d0e1"}, "zeta": 9, "alpha": 9});
    let bob = json!({"_id": 2, "when": {"$date": "2024-01-02T03:04:05.006Z"}});
    let more = json!({"getMore": {"$numberLong": "77"}, "collection": "orders"});
    let documents = Documents::of(&capture(vec![
        (
            find(json!({"customer": "ann"})),
            batch(true, json!([ann]), 77),
        ),
        (
            call("getMore", "orders", more),
            batch(false, json!([bob]), 0),
        ),
        (find(json!({})), batch(true, json!([later]), 0)),
    ]));
    assert_eq!(documents.count(), 2);
    let script = documents.script();
    assert!(
        script.contains(
            r#"{\"_id\":{\"$oid\":\"65a1b2c3d4e5f6a7b8c9d0e1\"},\"zeta\":1,\"alpha\":2}"#
        ),
        "{script}"
    );
    assert!(script.contains(r#"{\"_id\":2,\"when\":{\"$date\":\"2024-01-02T03:04:05.006Z\"}}"#));
    assert!(script.contains("bypassDocumentValidation: true") && script.contains("upsert: true"));
    assert!(
        documents
            .full
            .contains(&("shop".to_owned(), "orders".to_owned()))
    );
}

/// A document that a recorded insert or upsert made first is made again by
/// replay, so it is not seeded.
#[test]
fn documents_that_the_capture_made_are_not_seeded() {
    let insert = call(
        "insert",
        "orders",
        json!({"insert": "orders", "documents": [{"_id": 1}]}),
    );
    let update = call(
        "update",
        "orders",
        json!({"update": "orders", "updates": [{"q": {"_id": 2}}]}),
    );
    let documents = Documents::of(&capture(vec![
        (insert, reply(json!({"n": 1}))),
        (
            update,
            reply(json!({"n": 1, "upserted": [{"index": 0, "_id": 2}]})),
        ),
        (
            find(json!({})),
            batch(true, json!([{"_id": 1}, {"_id": 2}, {"_id": 3}]), 0),
        ),
    ]));
    assert_eq!(documents.count(), 1);
    assert!(documents.script().contains(r#"{\"_id\":3}"#));
}

/// Only whole documents are seeded: an aggregate that changes documents and
/// the value of a findAndModify after its change are not.
#[test]
fn computed_and_changed_documents_are_not_seeded() {
    let group = json!({"aggregate": "orders", "pipeline": [{"$group": {"_id": "$customer"}}]});
    let matched = json!({"aggregate": "orders", "pipeline": [{"$match": {"x": 1}}]});
    let after = json!({"findAndModify": "orders", "query": {"_id": 5}, "new": true});
    let before = json!({"findAndModify": "orders", "query": {"_id": 6}, "new": false});
    let value = |id: i64| reply(json!({"lastErrorObject": {"n": 1}, "value": {"_id": id}}));
    let documents = Documents::of(&capture(vec![
        (
            call("aggregate", "orders", group),
            batch(true, json!([{"_id": "ann"}]), 0),
        ),
        (
            call("aggregate", "orders", matched),
            batch(true, json!([{"_id": 4}]), 0),
        ),
        (call("findAndModify", "orders", after), value(5)),
        (call("findAndModify", "orders", before), value(6)),
    ]));
    let script = documents.script();
    assert_eq!(documents.count(), 2, "{script}");
    assert!(script.contains(r#"{\"_id\":4}"#) && script.contains(r#"{\"_id\":6}"#));
}

/// A masked value inside a type wrapper is written as the mask, as the SDK
/// reads it in replay.
#[test]
fn a_masked_wrapper_is_seeded_as_its_mask() {
    let mask = "redacted-0123456789abcdef0123456789abcdef";
    let doc = json!({"_id": 1, "big": {"$numberLong": mask}, "email": mask});
    let documents = Documents::of(&capture(vec![(
        find(json!({})),
        batch(true, json!([doc]), 0),
    )]));
    let expected = format!(r#"{{\"_id\":1,\"big\":\"{mask}\",\"email\":\"{mask}\"}}"#);
    assert!(
        documents.script().contains(&expected),
        "{}",
        documents.script()
    );
}

/// A read that gives its recorded result, a read by the `_id` of a seeded
/// document, and a read of a collection read in full prove the state. A
/// changed read by another field does not.
#[test]
fn only_reads_by_id_or_of_a_full_collection_or_as_recorded_are_complete() {
    let recorded = find(json!({"customer": "ann"}));
    let result = batch(true, json!([{"_id": 1, "customer": "ann"}]), 0);
    let documents = Documents::of(&capture(vec![(recorded.clone(), result.clone())]));
    // The same result with another cursor id and cluster time.
    let mut again = result.clone();
    again["ok"]["reply"]["cursor"]["id"] = json!({"$numberLong": "0"});
    again["ok"]["reply"]["operationTime"] = json!({"$timestamp": {"t": 1, "i": 1}});
    again["ok"]["reply"]["electionId"] = json!({"$oid": "7fffffff0000000000000001"});
    again["ok"]["reply"]["$keys"] = json!(["cursor", "electionId", "ok"]);
    assert!(documents.incomplete(&[live(recorded, again)], 0).is_none());
    let changed = find(json!({"customer": "ann", "quantity": {"$gt": 0}}));
    let reason = documents
        .incomplete(&[live(changed, result.clone())], 0)
        .unwrap()
        .reason;
    assert!(reason.contains("can read documents of shop.orders that the capture never read"));
    for filter in [json!({"_id": 1}), json!({"_id": {"$in": [1]}, "x": 2})] {
        let by_id = live(find(filter), result.clone());
        assert!(documents.incomplete(&[by_id], 0).is_none());
    }
    let unknown = live(find(json!({"_id": {"$eq": 2}})), result.clone());
    assert!(documents.incomplete(&[unknown], 0).is_some());
    let update = call(
        "update",
        "orders",
        json!({"updates": [{"q": {"_id": 1}, "u": {}}]}),
    );
    assert!(
        documents
            .incomplete(&[live(update, reply(json!({"n": 1})))], 0)
            .is_none()
    );
    // A write that reads no document is not checked.
    let insert = call("insert", "orders", json!({"documents": [{"_id": 9}]}));
    assert!(
        documents
            .incomplete(&[live(insert, reply(json!({"n": 1})))], 0)
            .is_none()
    );

    let full = Documents::of(&capture(vec![(find(json!({})), result.clone())]));
    let changed = find(json!({"customer": "bob"}));
    assert!(full.incomplete(&[live(changed, result)], 0).is_none());
}

/// A document with no `_id` cannot be placed, and the reason says to keep
/// `_id` in the projection.
#[test]
fn a_document_without_id_cannot_be_placed() {
    let projected = call(
        "find",
        "orders",
        json!({"filter": {"x": 1}, "projection": {"_id": 0}}),
    );
    let documents = Documents::of(&capture(vec![(
        projected.clone(),
        batch(true, json!([{"x": 1}]), 0),
    )]));
    assert_eq!(documents.count(), 0);
    let other = batch(true, json!([{"x": 2}]), 0);
    let reason = documents
        .incomplete(&[live(projected, other)], 0)
        .unwrap()
        .reason;
    assert!(
        reason.contains("they hold no _id. Keep _id in the projection"),
        "{reason}"
    );
}

/// A document seeded only from projected reads lacks the other fields, so a
/// changed read that returns them proves nothing.
#[test]
fn a_projected_document_lacks_the_fields_that_were_never_read() {
    let body = json!({"filter": {"_id": 1}, "projection": {"name": 1}});
    let documents = Documents::of(&capture(vec![(
        call("find", "orders", body),
        batch(true, json!([{"_id": 1, "name": "a"}]), 0),
    )]));
    let found = batch(true, json!([{"_id": 1, "name": "a"}]), 0);
    let whole = live(find(json!({"_id": 1})), found.clone());
    let reason = documents.incomplete(&[whole], 0).unwrap().reason;
    assert!(
        reason.contains("seeded from reads with a projection"),
        "{reason}"
    );
    let named = json!({"filter": {"_id": 1}, "projection": {"name": 1}, "batchSize": 9});
    let same_fields = live(call("find", "orders", named), found);
    assert!(documents.incomplete(&[same_fields], 0).is_none());
}

/// Documents share the seeded limit with the rows and cache keys of the
/// other seed parts.
#[test]
fn documents_share_the_seeded_limit() {
    let documents = Documents::of(&capture(vec![(
        find(json!({})),
        batch(true, json!([{"_id": 1}, {"_id": 2}]), 0),
    )]));
    assert!(documents.incomplete(&[], SEEDED_ROWS - 2).is_none());
    let reason = documents.incomplete(&[], SEEDED_ROWS - 1).unwrap().reason;
    assert!(reason.contains(&format!(
        "{} rows, cache keys, and documents",
        SEEDED_ROWS + 1
    )));
}

#[test]
fn a_network_error_is_a_server_failure_and_a_command_error_is_not() {
    let error = |name: &str, code: i64| {
        let error = json!({"name": name, "message": "m", "code": code});
        live(find(json!({})), json!({"ok": {"error": error}}))
    };
    assert!(server_failure(&[error("MongoServerError", 11000)]).is_none());
    assert!(server_failure(&[error("MongoNetworkError", 0)]).is_some());
    assert!(server_failure(&[error("MongoServerError", 91)]).is_some());
}

/// A changed aggregate that joins another collection can read documents
/// that the capture never read, also when it matches by `_id`.
#[test]
fn a_changed_join_is_incomplete() {
    let result = batch(true, json!([{"_id": 1}]), 0);
    let documents = Documents::of(&capture(vec![(find(json!({})), result.clone())]));
    let lookup = json!({"$lookup": {"from": "users", "as": "u", "pipeline": []}});
    let pipeline = json!([{"$match": {"_id": 1}}, {"$facet": {"a": [lookup]}}]);
    let joined = call("aggregate", "orders", json!({"pipeline": pipeline}));
    let reason = documents
        .incomplete(&[live(joined, result)], 0)
        .unwrap()
        .reason;
    assert!(
        reason.contains("$lookup can read documents of another collection"),
        "{reason}"
    );
}

/// Decision 268 (trial 26): a fix changed a read from a wrong field to
/// `email`, and the capture read no document. The new read stops at the
/// collection and takes documents as an answer. The answered documents are
/// seeded, and the read is complete only when its result holds them.
#[test]
fn a_changed_read_takes_documents_as_an_answer() {
    let mask = "redacted-0123456789abcdef0123456789abcdef@redacted.invalid";
    let missed = find(json!({"emailAddress": mask}));
    let ann = json!({"_id": {"$oid": "65a1b2c3d4e5f6a7b8c9d0e1"}, "email": mask});
    let bob = json!({"$oid": "65a1b2c3d4e5f6a7b8c9d0e9"});
    let read = json!({"_id": bob, "email": "bob"});
    let mut recorded = capture(vec![
        (missed.clone(), batch(true, json!([]), 0)),
        (find(json!({"_id": bob})), batch(true, json!([read]), 0)),
    ]);
    let fixed = find(json!({"email": mask}));
    let found = |documents: Value| live(fixed.clone(), batch(true, documents, 0));
    let stop = Documents::of(&recorded).incomplete(&[found(json!([ann]))], 0);
    let stop = stop.unwrap().unrecorded.unwrap();
    let unread = Some(Unread::Documents("shop".into(), "orders".into()));
    assert_eq!((&stop.call, &stop.unread), (&fixed, &unread));
    // What the seeded server found becomes the answer file (decision 293).
    assert_eq!(stop.found, Some(json!({"ok": {"documents": [ann]}})));
    // A recorded read that changed takes no answer.
    let again =
        Documents::of(&recorded).incomplete(&[live(missed, batch(true, json!([ann]), 0))], 0);
    assert!(again.unwrap().unrecorded.is_none());
    // An answer names each `_id` once. A document that the capture read
    // keeps its recorded fields, so an answer never hides it (decision 293).
    let answer = |documents: Value| json!({"ok": {"documents": documents}});
    let ns = ("shop".to_owned(), "orders".to_owned());
    assert!(answer_documents(&recorded, &ns, &answer(json!([read]))).is_ok());
    assert!(answer_documents(&recorded, &ns, &answer(json!([ann, ann]))).is_err());
    let stored = answer_documents(&recorded, &ns, &answer(json!([ann]))).unwrap();
    let mut effect = Effect::new(2, fixed.clone(), stored);
    effect = effect.into_answer();
    recorded.target.effects.push(effect);
    let documents = Documents::of(&recorded);
    let seeded =
        format!(r#"{{\"_id\":{{\"$oid\":\"65a1b2c3d4e5f6a7b8c9d0e1\"}},\"email\":\"{mask}\"}}"#);
    assert!(
        documents.script().contains(&seeded),
        "{}",
        documents.script()
    );
    assert!(documents.incomplete(&[found(json!([ann]))], 0).is_none());
    // A result without the answered document: the answer does not match the filter.
    let missing = documents.incomplete(&[found(json!([]))], 0).unwrap();
    assert!(
        missing.reason.contains("lacks a document of its answer"),
        "{}",
        missing.reason
    );
    assert!(missing.unrecorded.is_none());
}

/// Decision 293: a filter that fixes each field of a unique index of the
/// seeded server reads at most one document. The read is complete when it
/// found that document and the capture made or read it. A field with no
/// unique index, a value of another document, and a read that found nothing
/// are not proven.
#[test]
fn a_filter_by_a_unique_index_reads_at_most_one_document() {
    let mask = "redacted-0123456789abcdef0123456789abcdef@redacted.invalid";
    let ann = json!({"_id": 7, "email": mask, "plan": "pro"});
    let insert = call("insert", "orders", json!({"documents": [ann]}));
    let documents = Documents::of(&capture(vec![(insert, reply(json!({"n": 1})))]));
    let unique = documents.clone().indexed(vec![(
        ("shop".into(), "orders".into()),
        vec!["email".into()],
    )]);
    let read = |filter: Value, found: Value| live(find(filter), batch(true, found, 0));
    assert!(
        unique
            .incomplete(&[read(json!({"email": mask}), json!([ann]))], 0)
            .is_none()
    );
    let eq = read(json!({"email": {"$eq": mask}}), json!([ann]));
    assert!(unique.incomplete(&[eq], 0).is_none());
    assert!(
        documents
            .incomplete(&[read(json!({"email": mask}), json!([ann]))], 0)
            .is_some()
    );
    let other = read(
        json!({"email": "redacted-other@redacted.invalid"}),
        json!([ann]),
    );
    assert!(unique.incomplete(&[other], 0).is_some());
    let none = read(json!({"email": mask}), json!([]));
    assert!(unique.incomplete(&[none], 0).is_some());
    let bob = json!({"_id": 8, "email": mask});
    assert!(
        unique
            .incomplete(&[read(json!({"email": mask}), json!([bob]))], 0)
            .is_some()
    );
}

/// Decision 304: a document that a live insert made, by the `_id` that its
/// command gave, is made in replay, so a read of that `_id` is proven.
#[test]
fn a_document_that_a_live_insert_made_is_known_by_its_id() {
    let documents = Documents::of(&capture(vec![]));
    let made = json!({"_id": 9, "plan": "pro"});
    let insert = call("insert", "orders", json!({"documents": [made]}));
    let insert = live(insert, reply(json!({"n": 1})));
    let read = live(find(json!({"_id": 9})), batch(true, json!([made]), 0));
    assert!(documents.incomplete(&[insert, read.clone()], 0).is_none());
    assert!(documents.incomplete(&[read], 0).is_some());
}

/// Trial 41 (decision 311): an answer gave `_id` as a string, as the app's
/// JSON shows it, while the capture filtered `_id` by an `ObjectId`. MongoDB
/// matches no value of another type class, so the answer is refused. Numbers
/// are one class, a masked value hides its type, and a field that the
/// capture never held takes any type.
#[test]
fn an_answer_keeps_the_type_class_that_the_capture_recorded() {
    let id = json!({"$oid": "65a1b2c3d4e5f6a7b8c9d0f2"});
    let when = json!({"$date": "2026-12-08T10:00:00.000Z"});
    let mask = "redacted-0123456789abcdef0123456789abcdef@redacted.invalid";
    let read = json!({"_id": id, "count": {"$numberLong": "7"}, "at": when,
        "card": {"$numberLong": mask}, "address": {"city": "Oslo"}});
    let recorded = capture(vec![
        (
            find(json!({"_id": id, "enabled": true})),
            batch(true, json!([]), 0),
        ),
        (
            find(json!({"_id": {"$in": [id]}})),
            batch(true, json!([read]), 0),
        ),
    ]);
    let ns = ("shop".to_owned(), "orders".to_owned());
    let check = |document: Value| {
        answer_documents(&recorded, &ns, &json!({"ok": {"documents": [document]}}))
    };
    let refused = check(json!({"_id": "65a1b2c3d4e5f6a7b8c9d0f2"})).unwrap_err();
    assert!(
        refused.starts_with(
            "document 0: _id is a string, but the capture holds it as an \
             ObjectId in shop.orders"
        ),
        "{refused}"
    );
    assert!(check(json!({"_id": id})).is_ok());
    assert!(check(json!({"_id": id, "count": 3.5})).is_ok());
    assert!(check(json!({"_id": id, "at": "2026-12-08T10:00:00.000Z"})).is_err());
    assert!(check(json!({"_id": id, "address": {"city": 7}})).is_err());
    assert!(check(json!({"_id": id, "card": "4111", "enabled": true, "new": "x"})).is_ok());
    assert!(check(json!({"_id": id, "enabled": "yes"})).is_err());
    // Another collection holds its own types.
    let other = ("shop".to_owned(), "users".to_owned());
    let answer = json!({"ok": {"documents": [{"_id": "u1"}]}});
    assert!(answer_documents(&recorded, &other, &answer).is_ok());
}

/// Decision 319: a projection read two customers without their `email`,
/// which a unique index holds. MongoDB indexes a missing field as null, so
/// the second upsert broke the index. The script gives each missing field
/// of a unique index a stand-in from the `_id` of its document.
#[test]
fn documents_without_a_unique_field_get_a_stand_in_for_each_id() {
    let ann = json!({"_id": 1, "name": "Ann"});
    let bob = json!({"_id": 2, "name": "Bob"});
    let documents = Documents::of(&capture(vec![(
        find(json!({})),
        batch(true, json!([ann, bob]), 0),
    )]));
    let script = documents.script();
    let (stand_ins, rest) = script.split_once("for (const [name").unwrap();
    assert!(stand_ins.contains("i.unique && !i.sparse && !i.partialFilterExpression"));
    assert!(stand_ins.contains("doc[f] = 'reproit-stand-in-' + EJSON.stringify(doc._id)"));
    assert!(
        rest.contains("replacement: standIns(doc, fields)"),
        "{script}"
    );
}
