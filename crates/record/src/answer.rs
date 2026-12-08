//! A result that a developer writes for a call with no recording
//! (`reproit port --answer`), in the stored form `{"ok": ...}` or
//! `{"error": ...}`. It must have the shape that the hook of the call kind
//! reads in both SDKs, so a wrong answer never reaches the app.
//!
//! Http and env calls take an answer. A database read takes rows of its table
//! where seeded replay stopped, and seeded replay writes them as seed rows. A
//! MongoDB read takes the documents that it returns (decision 268). A
//! cache read takes none: seeded replay gives an unread key no value, as an
//! empty cache does. Ordered kinds match by recorded order, and a crypto
//! result is computed, so they take none.

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::body::Body;
use crate::effect::{Call, EffectKind, System};

/// The kinds that take an answer.
pub const ANSWERED_KINDS: [EffectKind; 3] =
    [EffectKind::Http, EffectKind::Env, EffectKind::Database];

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Stored {
    Ok(Value),
    Error(Value),
}

/// The response of an http call, as the http hooks record it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpResponse {
    status: u16,
    #[serde(default)]
    headers: Vec<(String, String)>,
    body: Body,
}

/// Rows of the table that a database read can address, by column name. No
/// row says that no row matches (decision 304). `example` is a template row
/// that the CLI writes for the developer, and replay never reads it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rows {
    rows: Vec<Map<String, Value>>,
    #[serde(default, rename = "example")]
    _example: Option<Map<String, Value>>,
}

/// The documents that a MongoDB read returns, each with its `_id`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Documents {
    documents: Vec<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvValue {
    #[serde(rename = "value")]
    _value: String,
}

/// Checks that `result` is a valid stored result for `call`. The error
/// names the kind and the shape that it expected.
pub fn check(call: &Call, result: &Value) -> Result<(), String> {
    let kind = call.kind();
    if !ANSWERED_KINDS.contains(&kind) {
        return Err(refusal(kind));
    }
    let stored = Stored::deserialize(result).map_err(|_| expected(call))?;
    let fits = match (kind, stored) {
        (EffectKind::Http, Stored::Ok(value)) => http_fits(&value),
        (EffectKind::Env, Stored::Ok(value)) => EnvValue::deserialize(&value).is_ok(),
        (EffectKind::Database, Stored::Ok(value)) if is_mongodb(call) => {
            let id = |d: &Map<String, Value>| d.get("_id").is_some_and(|v| !v.is_null());
            Documents::deserialize(&value)
                .is_ok_and(|d| !d.documents.is_empty() && d.documents.iter().all(id))
        }
        (EffectKind::Database, Stored::Ok(value)) => {
            Rows::deserialize(&value).is_ok_and(|rows| rows.rows.iter().all(|r| !r.is_empty()))
        }
        // A failed read is not seed state: the rows must say what the read finds.
        (EffectKind::Database, Stored::Error(_)) | (_, Stored::Ok(_)) => false,
        (EffectKind::Env, Stored::Error(value)) => {
            matches!(value.as_str(), Some("not_present" | "not_unicode"))
        }
        // The Rust SDK stores a message, the TypeScript SDK the thrown error's fields.
        (_, Stored::Error(value)) => {
            value.is_string() || value.get("message").is_some_and(Value::is_string)
        }
    };
    fits.then_some(()).ok_or_else(|| expected(call))
}

fn is_mongodb(call: &Call) -> bool {
    matches!(call.statement(), Some((System::Mongodb, ..)))
}

fn http_fits(value: &Value) -> bool {
    let Ok(response) = HttpResponse::deserialize(value) else {
        return false;
    };
    let valid_headers = response.headers.iter().all(|(name, _)| !name.is_empty());
    // A digest cannot be sent again, and base64 must decode.
    let sendable = !response.body.is_digest_only() && response.body.to_bytes().is_some();
    (100..=599).contains(&response.status) && valid_headers && sendable
}

fn refusal(kind: EffectKind) -> String {
    match kind {
        EffectKind::Cache => "a cache call takes no answer: seeded replay gives a key that the \
             capture never read no value, as an empty cache does"
            .into(),
        _ => format!(
            "a {kind} call takes no answer: only http, env, and database read calls take one"
        ),
    }
}

/// What an answer for `call` must look like.
pub fn expected(call: &Call) -> String {
    match call.kind() {
        EffectKind::Database if is_mongodb(call) => "a MongoDB answer must be {\"ok\": \
             {\"documents\": [{\"_id\": <value>, \"<field>\": <value>}]}}: one or more documents \
             that the read returns, each with its _id, with values as the capture shows them, \
             masked values too"
            .into(),
        EffectKind::Http => "an http answer must be {\"ok\": {\"status\": 200, \"headers\": [], \
             \"body\": {\"encoding\": \"json\", \"value\": {}}}} or {\"error\": \"<message>\"}. \
             The status is 100 to 599. The body encoding is empty, json, text, or base64"
            .into(),
        EffectKind::Env => "an env answer must be {\"ok\": {\"value\": \"<text>\"}} or \
             {\"error\": \"not_present\"}"
            .into(),
        EffectKind::Database => "a database answer must be {\"ok\": {\"rows\": [{\"<column>\": \
             <value>}]}}: the rows of the table that the read can address, by column name, or no \
             row when no row matches"
            .into(),
        other => refusal(other),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn http() -> Call {
        Call::Http {
            method: "POST".into(),
            url: "http://payments.test/charge".into(),
            headers: vec![],
            body: Body::Empty,
        }
    }

    fn env() -> Call {
        Call::Env {
            name: "PAYMENTS_URL".into(),
        }
    }

    #[test]
    fn an_answer_must_fit_its_call_kind() {
        let response = json!({"ok": {"status": 200, "headers": [["content-type", "application/json"]],
            "body": {"encoding": "json", "value": {"paid": true}}}});
        assert_eq!(check(&http(), &response), Ok(()));
        assert_eq!(
            check(&http(), &json!({"error": "connection refused"})),
            Ok(())
        );
        let thrown = json!({"error": {"name": "Error", "message": "refused", "code": null}});
        assert_eq!(check(&http(), &thrown), Ok(()));
        assert_eq!(
            check(&env(), &json!({"ok": {"value": "http://pay"}})),
            Ok(())
        );
        assert_eq!(check(&env(), &json!({"error": "not_present"})), Ok(()));
        // An env answer for an http call, and the other way round.
        let wrong = check(&http(), &json!({"ok": {"value": "x"}})).unwrap_err();
        assert!(wrong.starts_with("an http answer must be"), "{wrong}");
        let wrong = check(&env(), &response).unwrap_err();
        assert!(wrong.starts_with("an env answer must be"), "{wrong}");
    }

    #[test]
    fn a_broken_answer_is_refused() {
        let ok = |value: Value| json!({ "ok": value });
        let body = json!({"encoding": "empty"});
        for bad in [
            json!({"status": 200, "headers": []}),
            json!({"status": 99, "headers": [], "body": body}),
            json!({"status": 600, "headers": [], "body": body}),
            json!({"status": 200, "headers": [], "body": {"encoding": "digest", "digest": "x", "size": 1}}),
            json!({"status": 200, "headers": [], "body": {"encoding": "base64", "data": "%%"}}),
            json!({"status": 200, "headers": [], "body": body, "extra": 1}),
        ] {
            assert!(check(&http(), &ok(bad.clone())).is_err(), "{bad}");
        }
        assert!(check(&http(), &json!({"ok": {}, "error": "x"})).is_err());
        assert!(check(&http(), &json!({"result": {}})).is_err());
        assert!(check(&http(), &json!([])).is_err());
        assert!(check(&env(), &json!({"error": "gone"})).is_err());
        assert!(check(&env(), &json!({"ok": {"value": 7}})).is_err());
    }

    #[test]
    fn a_database_answer_is_rows_by_column() {
        let query = Call::Database {
            system: System::Postgres,
            sql: "SELECT shipping_cents FROM regions WHERE code = $1".into(),
            params: vec![json!("EU")],
        };
        let rows = json!({"ok": {"rows": [{"code": "EU", "shipping_cents": 500}]}});
        assert_eq!(check(&query, &rows), Ok(()));
        // No row matches (decision 304). The template row is not read.
        let none = json!({"ok": {"rows": [], "example": {"code": "EU"}}});
        assert_eq!(check(&query, &none), Ok(()));
        for bad in [
            json!({"ok": {"rows": [], "example": []}}),
            json!({"ok": {"rows": [{}]}}),
            json!({"ok": {"rows": [[1, 2]]}}),
            json!({"ok": {"rows": [{"code": "EU"}], "rows_affected": 1}}),
            json!({"ok": [{"code": "EU"}]}),
            json!({"error": "no such row"}),
            json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}}),
        ] {
            let refused = check(&query, &bad).unwrap_err();
            assert!(
                refused.starts_with("a database answer must be"),
                "{bad}: {refused}"
            );
        }
    }

    /// Decision 268: a MongoDB read takes documents, each with its `_id`.
    /// A masked value is a value like any other.
    #[test]
    fn a_mongodb_answer_is_documents_with_an_id() {
        let find = Call::Database {
            system: System::Mongodb,
            sql: r#"{"collection":"customers","db":"service","op":"find"}"#.into(),
            params: vec![
                json!({"find": "customers", "filter": {"email": "redacted-0a@redacted.invalid"}}),
            ],
        };
        let id = json!({"$oid": "65a1b2c3d4e5f6a7b8c9d0e1"});
        let mask = "redacted-0123456789abcdef0123456789abcdef@redacted.invalid";
        let documents = json!({"ok": {"documents": [{"_id": id, "email": mask, "name": "Ann"}]}});
        assert_eq!(check(&find, &documents), Ok(()));
        for bad in [
            json!({"ok": {"documents": []}}),
            json!({"ok": {"documents": [{"email": mask}]}}),
            json!({"ok": {"documents": [{"_id": null}]}}),
            json!({"ok": {"documents": [[1]]}}),
            json!({"ok": {"rows": [{"_id": 1}]}}),
            json!({"ok": {"documents": [{"_id": 1}], "cursor": {}}}),
            json!({"error": "no such document"}),
        ] {
            let refused = check(&find, &bad).unwrap_err();
            assert!(
                refused.starts_with("a MongoDB answer must be"),
                "{bad}: {refused}"
            );
        }
    }

    #[test]
    fn cache_and_ordered_calls_take_no_answer() {
        let get = Call::Cache {
            command: "GET".into(),
            args: vec![json!("k")],
        };
        let refused = check(&get, &json!({"ok": "v"})).unwrap_err();
        assert!(refused.contains("empty cache"), "{refused}");
        let clock = Call::Clock {
            source: "wall".into(),
        };
        let refused = check(&clock, &json!({"ok": 1})).unwrap_err();
        assert!(
            refused.contains("only http, env, and database"),
            "{refused}"
        );
    }
}
