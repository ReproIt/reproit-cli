//! The parts of a journal record that the recorder writes, not the app: the
//! record's own `name` key, and the column metadata (`fields`, `origins`) of
//! a database result. Capture redaction never masks them (`without_schema`),
//! so a rule name found there must not make the journal parse the record.
//! With a `$.name` rule, these parts made every request record and every
//! database record parse (trial 12).
//!
//! The scan works on the record's bytes. It reads only the structure of
//! the JSON, with no allocation for values, in one pass over each part.

use std::ops::Range;

/// The byte ranges of the recorder's own parts of a record.
#[derive(Default)]
pub(super) struct RecorderParts(Vec<Range<usize>>);

impl RecorderParts {
    /// The parts of `json`. A record that is not a well-formed object has
    /// none, so every hit in it counts, as before.
    pub(super) fn of(json: &[u8], database: bool) -> RecorderParts {
        RecorderParts(recorder_parts(json, database))
    }

    /// True when the `len` bytes at `at` are inside one part.
    pub(super) fn hold(&self, at: usize, len: usize) -> bool {
        self.0
            .iter()
            .any(|part| part.contains(&at) && at + len <= part.end)
    }
}

fn recorder_parts(json: &[u8], database: bool) -> Vec<Range<usize>> {
    let Some(record) = members(json, 0) else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    for member in &record {
        if member.key == b"name" {
            parts.push(member.key_span.clone());
        }
    }
    let result = record.iter().find(|m| m.key == b"result");
    let ok = result
        .filter(|_| database)
        .and_then(|result| members(json, result.value.start))
        .and_then(|result| result.into_iter().find(|m| m.key == b"ok"))
        .and_then(|ok| members(json, ok.value.start));
    for member in ok.into_iter().flatten() {
        if member.key == b"fields" || member.key == b"origins" {
            parts.push(member.value);
        }
    }
    parts
}

/// One member of a JSON object: the key with its quotes, the key text, and
/// the value.
struct Member<'a> {
    key_span: Range<usize>,
    key: &'a [u8],
    value: Range<usize>,
}

/// The members of the JSON object that starts at `at`. None when the bytes
/// there are not an object.
fn members(json: &[u8], at: usize) -> Option<Vec<Member<'_>>> {
    let mut members = Vec::new();
    let mut index = skip_space(json, at);
    if json.get(index) != Some(&b'{') {
        return None;
    }
    index = skip_space(json, index + 1);
    if json.get(index) == Some(&b'}') {
        return Some(members);
    }
    loop {
        if json.get(index) != Some(&b'"') {
            return None;
        }
        let key_end = string_end(json, index)?;
        let colon = skip_space(json, key_end);
        if json.get(colon) != Some(&b':') {
            return None;
        }
        let start = skip_space(json, colon + 1);
        let end = value_end(json, start)?;
        members.push(Member {
            key_span: index..key_end,
            key: &json[index + 1..key_end - 1],
            value: start..end,
        });
        index = skip_space(json, end);
        match json.get(index) {
            Some(b',') => index = skip_space(json, index + 1),
            Some(b'}') => return Some(members),
            _ => return None,
        }
    }
}

/// The end (exclusive) of the JSON value that starts at `at`.
fn value_end(json: &[u8], at: usize) -> Option<usize> {
    match *json.get(at)? {
        b'"' => string_end(json, at),
        b'{' | b'[' => {
            let mut depth = 0_usize;
            let mut index = at;
            while let Some(&byte) = json.get(index) {
                match byte {
                    b'"' => {
                        index = string_end(json, index)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        if depth == 0 {
                            return Some(index + 1);
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
            None
        }
        _ => {
            let scalar = |b: &u8| !matches!(b, b',' | b'}' | b']') && !b.is_ascii_whitespace();
            let len = json[at..].iter().take_while(|b| scalar(b)).count();
            (len > 0).then_some(at + len)
        }
    }
}

/// The end (exclusive) of the JSON string whose quote is at `at`.
fn string_end(json: &[u8], at: usize) -> Option<usize> {
    let mut index = at + 1;
    loop {
        let next = memchr::memchr2(b'"', b'\\', json.get(index..)?)?;
        match json[index + next] {
            b'\\' => index += next + 2,
            _ => return Some(index + next + 1),
        }
    }
}

fn skip_space(json: &[u8], at: usize) -> usize {
    let spaces = json.get(at..).unwrap_or_default();
    at + spaces
        .iter()
        .take_while(|b| b.is_ascii_whitespace())
        .count()
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use reproit_record::config::JsonPath;
    use serde_json::{Value, json};

    use super::recorder_parts;
    use crate::redact::Redactor;

    fn text(json: &str, database: bool) -> Vec<&str> {
        let parts = recorder_parts(json.as_bytes(), database);
        parts.into_iter().map(|part| &json[part]).collect()
    }

    fn redactor() -> Redactor {
        let fields = ["$.email", "$.name"].map(|p| JsonPath::try_from(p.to_owned()).unwrap());
        Redactor::with_test_key([7; 32], fields.to_vec())
    }

    fn database(params: &Value, rows: &Value, names: &[&str]) -> String {
        let fields: Vec<Value> = names
            .iter()
            .map(|n| json!({"name": n, "dataTypeID": 25}))
            .collect();
        let origins: Vec<Value> = names
            .iter()
            .map(|n| json!({"name": n, "table": "users", "column": n}))
            .collect();
        let result = json!({"ok": {"command": "SELECT", "rowCount": 1, "rows": rows,
            "fields": fields, "origins": origins, "server_version_num": 170_000}});
        let call = json!({"kind": "database", "call": {"sql": "SELECT sku FROM t WHERE a = $1", "params": params}});
        json!({"t": "effect", "id": "h1", "call": call, "result": result}).to_string()
    }

    #[test]
    fn the_record_name_key_and_the_result_schema_are_the_recorder_parts() {
        let begin =
            r#"{"t":"begin","id":"h1","name":"GET /users/:id","parent":null,"input":{"name":"x"}}"#;
        assert_eq!(text(begin, false), [r#""name""#]);
        let effect = database(&json!(["pen"]), &json!([{"sku": "pen"}]), &["sku"]);
        let parts = text(&effect, true);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(
            parts[0].starts_with(r#"[{"dataTypeID":25,"name":"sku"}"#),
            "{parts:?}"
        );
        assert!(parts[1].contains(r#""column":"sku""#), "{parts:?}");
        // A cache value is never schema.
        assert_eq!(text(&effect, false), [] as [&str; 0]);
    }

    #[test]
    fn a_malformed_record_has_no_recorder_parts() {
        for json in [
            r#"{"name":"x""#,
            r#"{"name" "x"}"#,
            r#"["name"]"#,
            r#"{"name":"x\"}"#,
            "",
        ] {
            assert!(recorder_parts(json.as_bytes(), true).is_empty(), "{json}");
        }
        // Escapes and brackets inside strings do not end a value early.
        let tricky =
            r#"{"t":"effect","result":{"ok":{"rows":["}]\"fields\":["],"fields":[{"name":"a"}]}}}"#;
        assert_eq!(text(tricky, true), [r#"[{"name":"a"}]"#]);
    }

    /// Regression (trial 12): with a `$.name` rule, a request record and a
    /// database result with no data under a rule are written with no parse,
    /// and a forced parse gives the same record.
    #[test]
    fn a_name_rule_does_not_parse_the_recorder_parts() {
        let redactor = redactor();
        let begin = r#"{"t":"begin","id":"h1","name":"GET /users/:id","parent":null,"input":{"kind":"http","input":{"method":"GET","path":"/users/2","headers":[["host","api"]],"body":{"raw":"","content_type":null}}},"at_us":5}"#;
        let effect = database(&json!(["pen"]), &json!([{"sku": "pen"}]), &["sku", "name"]);
        let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        for record in [begin, effect.as_str()] {
            let out = redactor.journal(record.as_bytes(), false).unwrap();
            assert!(matches!(out, Cow::Borrowed(_)), "{record}");
        }
        // A parse writes an empty raw body in the record format, and
        // changes nothing else.
        let mut forced = value(&redactor.journal(begin.as_bytes(), true).unwrap());
        forced["input"]["input"]["body"] = json!({"raw": "", "content_type": null});
        assert_eq!(forced, value(begin.as_bytes()));
        let forced = redactor.journal(effect.as_bytes(), true).unwrap();
        assert_eq!(value(&forced), value(effect.as_bytes()));
    }

    /// The app's data stays redacted: a row under the rule, a row with an
    /// app key `fields` that holds a `name`, and a parameter of a column
    /// that the SQL text names.
    #[test]
    fn a_name_rule_still_masks_the_app_data() {
        let redactor = redactor();
        let masked = |record: &str, secret: &str| {
            let out = redactor.journal(record.as_bytes(), false).unwrap();
            !String::from_utf8_lossy(&out).contains(secret)
        };
        let row = database(
            &json!(["pen"]),
            &json!([{"name": "Ada Lovelace"}]),
            &["name"],
        );
        assert!(masked(&row, "Ada Lovelace"));
        // The schema names the same column: the row still counts.
        let hash = database(
            &json!([]),
            &json!([{"passwordHash": "hash-of-ada"}]),
            &["passwordHash"],
        );
        assert!(masked(&hash, "hash-of-ada"));
        let nested = json!([{"meta": {"fields": [{"name": "Grace Hopper"}]}}]);
        assert!(masked(
            &database(&json!([]), &nested, &["meta"]),
            "Grace Hopper"
        ));
        let insert = json!({"t": "effect", "id": "h1", "call": {"kind": "database", "call": {
            "sql": "INSERT INTO users (name) VALUES ($1)", "params": ["Alan Turing"]}},
            "result": {"ok": {"command": "INSERT", "rowCount": 1, "rows": [], "fields": [], "origins": []}}});
        assert!(masked(&insert.to_string(), "Alan Turing"));
        let query = r#"{"t":"begin","id":"h1","name":"GET /a?name=Ada%20Lovelace","parent":null,"input":{"kind":"http","input":{"method":"GET","path":"/a?name=Ada%20Lovelace","headers":[],"body":{"raw":"","content_type":null}}},"at_us":5}"#;
        assert!(masked(query, "Ada%20Lovelace"));
    }
}
