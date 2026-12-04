//! The review list of a kept check: each value that the check stores, whole,
//! with its place. The scan finds values with a shape (a card, a token, an
//! email). A name or an address has no shape, so a person reads this list
//! before a commit. `keep` and `port` print it.
//!
//! The list skips only what the recorder writes and what holds no app data:
//! IDs, times, call keys, digests, and the results of clock and random
//! calls, which `keep` replaces with fresh bytes. It has no cut and no item
//! limit: a part that it does not show could hold the value that matters.
//! The capture bounds it, because `decode_capture` refuses a capture above
//! 8 MiB.

use reproit_engine::redact::is_masked;
use reproit_record::{Body, Capture, Effect, EffectKind, Input, Operation, Outcome};
use serde_json::Value;

use crate::commands::keep::{JSON_PATH, walk};

/// Prints the list under the line that asks for a review.
pub fn print_fields(fields: &[String]) {
    println!("  stored fields (review before you commit):");
    for field in fields {
        println!("    {field}");
    }
}

/// Each stored value of `capture`, as `<place> = <value>`.
pub fn stored_fields(capture: &Capture) -> Vec<String> {
    let mut fields = Vec::new();
    for operation in capture.operations() {
        let id = operation.id.as_str();
        fields.extend(input_fields(id, &operation.input));
        for effect in &operation.effects {
            fields.extend(effect_fields(id, effect));
        }
        // The expected outcome follows. The target's own outcome is listed
        // only when it holds other values.
        if !is_target(capture, operation) || !same_values(&operation.outcome, &capture.expected) {
            fields.extend(outcome_fields(
                &format!("{id} response"),
                &operation.outcome,
            ));
        }
    }
    fields.extend(outcome_fields("expected response", &capture.expected));
    fields
}

fn is_target(capture: &Capture, operation: &Operation) -> bool {
    operation.id == capture.target.id
}

fn same_values(left: &Outcome, right: &Outcome) -> bool {
    (&left.headers, &left.body, &left.error) == (&right.headers, &right.body, &right.error)
}

fn input_fields(id: &str, input: &Input) -> Vec<String> {
    match input {
        Input::Http {
            method,
            path,
            headers,
            body,
        } => {
            let mut fields = vec![format!("{id} {method} {}", shown_text(path))];
            fields.extend(header_fields(&format!("{id} request"), headers));
            fields.extend(body_fields(&format!("{id} request"), body));
            fields
        }
        Input::Job { message } => value_fields(&format!("{id} message"), message),
        Input::Cron { schedule } => vec![format!("{id} cron {}", shown_text(schedule))],
        Input::Startup {} | Input::Task {} => Vec::new(),
    }
}

/// The call and the result of one effect: SQL parameters and rows, an
/// outbound request and its response, cache arguments, an env value, and
/// each answer. A clock or random result is a recorder value, and keep
/// gives each random result fresh bytes.
fn effect_fields(id: &str, effect: &Effect) -> Vec<String> {
    let kind = effect.kind();
    if matches!(kind, EffectKind::Clock | EffectKind::Random) {
        return Vec::new();
    }
    let answered = if effect.answered { " (answered)" } else { "" };
    let label = format!("{id} effect {} {}{answered}", effect.seq, kind.as_str());
    // A call is `{"kind": ..., "call": {...}}`. Any other form is listed
    // whole, so no value is skipped.
    let mut call = serde_json::to_value(&effect.call).unwrap_or(Value::Null);
    if let Some(inner) = call.get_mut("call") {
        call = inner.take();
    }
    let mut fields = value_fields(&format!("{label} call"), &call);
    fields.extend(value_fields(&format!("{label} result"), &effect.result));
    fields
}

fn outcome_fields(label: &str, outcome: &Outcome) -> Vec<String> {
    let mut fields = header_fields(label, &outcome.headers);
    fields.extend(body_fields(label, &outcome.body));
    if let Some(error) = &outcome.error {
        let error = serde_json::to_value(error).unwrap_or(Value::Null);
        fields.extend(value_fields(&format!("{label} error"), &error));
    }
    fields
}

fn header_fields(label: &str, headers: &[(String, String)]) -> Vec<String> {
    let header =
        |(name, value): &(String, String)| format!("{label} header {name} = {}", shown_text(value));
    headers.iter().map(header).collect()
}

/// A JSON body by its own paths, a text or base64 body whole. A body above
/// its limit holds only a digest, so it has no value to list.
fn body_fields(label: &str, body: &Body) -> Vec<String> {
    match body {
        Body::Json { value } => value_fields(label, value),
        Body::Text { text } => vec![format!("{label} text = {}", shown_text(text))],
        Body::Base64 { data } => vec![format!("{label} base64 = {}", shown_text(data))],
        Body::Empty | Body::Digest { .. } => Vec::new(),
    }
}

fn value_fields(label: &str, value: &Value) -> Vec<String> {
    let mut fields = Vec::new();
    walk(value, "$", JSON_PATH, &mut |path, leaf| {
        fields.push(format!("{label} {path} = {}", shown(leaf)));
    });
    fields
}

/// One value, whole. A cut at 60 characters hid a card number at the end
/// of a free-text field (trial 13). A string is quoted and escaped, so a
/// newline, a control character, or a direction mark cannot hide text or
/// make a false line. A mask shows as `(redacted)`.
pub fn shown(leaf: &Value) -> String {
    match leaf.as_str() {
        Some(text) => shown_text(text),
        None => leaf.to_string(),
    }
}

fn shown_text(text: &str) -> String {
    if is_masked(text) {
        "(redacted)".to_owned()
    } else {
        format!("{text:?}")
    }
}

#[cfg(test)]
mod tests {
    use reproit_record::{Call, System};
    use serde_json::json;

    use super::*;

    fn line<'a>(fields: &'a [String], start: &str) -> &'a str {
        let found = fields.iter().find_map(|f| f.strip_prefix(start));
        found.unwrap_or_else(|| panic!("{start}: {fields:#?}"))
    }

    /// Regression (trial 13, blocker 2): the review list cut the free-text
    /// `gift_message` at 60 characters, before the card number at its end.
    /// The trial's slash form is not a card under decision 179, so neither
    /// redaction nor the scan finds it, and only the list shows it.
    #[test]
    fn the_review_list_shows_each_whole_value() {
        let card = "4111/1111/1111/1111";
        let message =
            format!("Happy birthday Dana! Enjoy the trip to Lisbon. Card exp 12/29: {card}");
        assert!(
            message.find(card) > Some(60),
            "the trial's cut must hide the card"
        );
        let mask = "redacted-0123456789abcdef0123456789abcdef";
        let tricks = "line one\nline two \u{202e}evil";
        let value = json!({"gift_message": message, "email": mask, "qty": 2, "tricks": tricks});
        let fields = body_fields("expected response", &Body::Json { value });
        let shown = |path: &str| line(&fields, &format!("expected response $.{path} = "));
        assert_eq!(shown("gift_message"), format!("{message:?}"));
        assert!(shown("gift_message").contains(card));
        assert_eq!(shown("email"), "(redacted)");
        assert_eq!(shown("qty"), "2");
        // A newline or a direction mark cannot make a false line or hide text.
        assert_eq!(shown("tricks"), r#""line one\nline two \u{202e}evil""#);
        assert!(fields.iter().all(|f| !f.contains('\n')), "{fields:?}");
    }

    /// The list skipped SQL parameters, rows, outbound bodies, and answers,
    /// and it showed only five items of an array.
    #[test]
    fn the_review_list_shows_parameters_rows_answers_and_every_item() {
        let insert = Call::Database {
            system: System::Postgres,
            sql: "INSERT INTO users (name, city) VALUES ($1, $2)".into(),
            params: vec![json!("Dag Hammar"), json!("Oslo")],
        };
        let rows = json!({"ok": {"rows": [{"id": 1, "name": "Dag Hammar"}]}});
        let charge = Call::Http {
            method: "POST".into(),
            url: "http://crm.test/notes".into(),
            headers: vec![("x-note".into(), "plain".into())],
            body: Body::Json {
                value: json!({"note": "call Dag back"}),
            },
        };
        let answer = json!({"ok": {"status": 200, "headers": [],
            "body": {"encoding": "json", "value": {"owner": "Ann Example"}}}});
        let mut answered = Effect::new(1, charge, answer);
        answered.answered = true;
        let mut fields = effect_fields("h1", &Effect::new(0, insert, rows));
        fields.extend(effect_fields("h1", &answered));
        assert_eq!(
            line(&fields, "h1 effect 0 database call $.params[0] = "),
            "\"Dag Hammar\""
        );
        assert_eq!(
            line(&fields, "h1 effect 0 database call $.params[1] = "),
            "\"Oslo\""
        );
        let row = "h1 effect 0 database result $.ok.rows[0].name = ";
        assert_eq!(line(&fields, row), "\"Dag Hammar\"");
        let body = "h1 effect 1 http (answered) call $.body.value.note = ";
        assert_eq!(line(&fields, body), "\"call Dag back\"");
        let owner = "h1 effect 1 http (answered) result $.ok.body.value.owner = ";
        assert_eq!(line(&fields, owner), "\"Ann Example\"");
        // Every item of an array, not the first five.
        let items: Vec<Value> = (0..12)
            .map(|n| json!({"name": format!("user {n}")}))
            .collect();
        let fields = value_fields("expected response", &Value::Array(items));
        assert_eq!(
            line(&fields, "expected response $[11].name = "),
            "\"user 11\""
        );
        // A clock or random result is not listed.
        let clock = Effect::new(
            2,
            Call::Clock {
                source: "wall".into(),
            },
            json!({"ok": 1}),
        );
        assert_eq!(effect_fields("h1", &clock), Vec::<String>::new());
    }
}
