//! A result that a developer writes for a call with no recording
//! (`reproit port --answer`). It has the form a capture stores:
//! `{"ok": <result>}` or `{"error": <error>}`. The result must have the shape
//! that the hook of the call kind reads, in both SDKs, so a wrong answer is
//! refused before replay and never reaches the app.
//!
//! Only http and env calls take an answer. A database or cache call runs in
//! seeded replay against the recorded rows, and an answer there would be
//! made-up database state. Clock, random, timer, and spawn calls match by
//! recorded order, and a crypto result is computed, so they take none.

use serde::Deserialize;
use serde_json::Value;

use crate::body::Body;
use crate::effect::{Call, EffectKind};

/// The kinds that take an answer.
pub const ANSWERED_KINDS: [EffectKind; 2] = [EffectKind::Http, EffectKind::Env];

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvValue {
    #[serde(rename = "value")]
    _value: String,
}

/// A failed call: the Rust SDK stores a message, the TypeScript SDK the
/// fields of the thrown error, with a message.
fn is_failure(value: &Value) -> bool {
    value.is_string() || value.get("message").is_some_and(Value::is_string)
}

/// Checks that `result` is a valid stored result for `call`. The error
/// names the kind and the shape that it expected.
pub fn check(call: &Call, result: &Value) -> Result<(), String> {
    let kind = call.kind();
    if !ANSWERED_KINDS.contains(&kind) {
        return Err(refusal(kind));
    }
    let stored = Stored::deserialize(result).map_err(|_| expected(kind))?;
    let fits = match (kind, stored) {
        (EffectKind::Http, Stored::Ok(value)) => http_fits(&value),
        (EffectKind::Env, Stored::Ok(value)) => EnvValue::deserialize(&value).is_ok(),
        (EffectKind::Env, Stored::Error(value)) => {
            matches!(value.as_str(), Some("not_present" | "not_unicode"))
        }
        (_, Stored::Error(value)) => is_failure(&value),
        (_, Stored::Ok(_)) => false,
    };
    fits.then_some(()).ok_or_else(|| expected(kind))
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
        EffectKind::Database | EffectKind::Cache => format!(
            "a {kind} call takes no answer: seeded replay runs it against the recorded rows"
        ),
        _ => format!("a {kind} call takes no answer: only http and env calls take one"),
    }
}

/// What an answer for `kind` must look like.
pub fn expected(kind: EffectKind) -> String {
    match kind {
        EffectKind::Http => "an http answer must be {\"ok\": {\"status\": 200, \"headers\": [], \
             \"body\": {\"encoding\": \"json\", \"value\": {}}}} or {\"error\": \"<message>\"}. \
             The status is 100 to 599. The body encoding is empty, json, text, or base64"
            .into(),
        EffectKind::Env => "an env answer must be {\"ok\": {\"value\": \"<text>\"}} or \
             {\"error\": \"not_present\"}"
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
    fn state_and_ordered_calls_take_no_answer() {
        let query = Call::Database {
            sql: "SELECT 1".into(),
            params: vec![],
        };
        let refused = check(&query, &json!({"ok": {"rows": []}})).unwrap_err();
        assert!(refused.contains("seeded replay"), "{refused}");
        let clock = Call::Clock {
            source: "wall".into(),
        };
        let refused = check(&clock, &json!({"ok": 1})).unwrap_err();
        assert!(refused.contains("only http and env"), "{refused}");
    }
}
