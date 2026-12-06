//! Field rules, secret names, and person fields inside JSON text (decision
//! 180): a row cached with `JSON.stringify`, a JSON body sent as text, a JSON
//! parameter. The app gets the recorded bytes back, and its own writer
//! decides the key order, spacing, and escapes (decision 153), so only the
//! bytes of each hidden value change, to the mask as a JSON string. A mask
//! holds only ASCII letters, digits, and `-.@:/$+=`, which no JSON writer
//! escapes. A rule applies by its last name at any depth. The scrub cannot do
//! this: it skips values under `MIN_SCRUB_CHARS` (`Mug` in trial 11) and
//! escapes.

use reproit_record::effect::{
    CardField, card_field, is_bare_name, is_person_field, is_secret_name, marks_person,
};
use reproit_record::limits::{JSON_TEXT_BYTES, JSON_TEXT_DEPTH};
use serde_json::Value;

use super::{Redactor, Secrets, each_leaf, is_card_value, is_masked, shape};

impl Redactor {
    /// Applies the rules inside each string of `value` that is JSON text.
    pub(super) fn mask_json_texts(&self, value: &mut Value, secrets: &mut Secrets) {
        each_leaf(value, &mut |leaf| {
            if let Value::String(text) = leaf {
                self.mask_json_text(text, secrets);
            }
        });
    }

    /// Applies the rules inside `text` when it is JSON text, and returns
    /// false when it is not.
    pub(super) fn mask_json_text(&self, text: &mut String, secrets: &mut Secrets) -> bool {
        if !starts_json(text) {
            return false;
        }
        let hidden = match read(text, &Mode::Rules(&self.names)) {
            Read::NotJson => return false,
            Read::Hidden(hidden) => hidden,
            // Fail closed: a value that the rules hide cannot be found, so
            // the whole text is the secret.
            Read::Unreadable => {
                let mut whole = Value::String(std::mem::take(text));
                self.mask_value(&mut whole, secrets);
                *text = whole.as_str().map(str::to_owned).unwrap_or_default();
                return true;
            }
        };
        let mut out = String::with_capacity(text.len());
        let (mut at, mut changed) = (0, false);
        for hidden in hidden {
            let mut masked = hidden.value.clone();
            if hidden.field {
                self.mask_subject(&mut masked, secrets);
            } else {
                self.mask_value(&mut masked, secrets);
            }
            // A value that stays (a random result) keeps its own bytes.
            if masked != hidden.value {
                out.push_str(&text[at..hidden.start]);
                out.push_str(&masked.to_string());
                (at, changed) = (hidden.end, true);
            }
        }
        if changed {
            out.push_str(&text[at..]);
            *text = out;
        }
        true
    }
}

/// True when `live` is `recorded` with any JSON value where `recorded` holds
/// a mask. The app can make a hidden value itself (a constant), as for a
/// database parameter (decision 165).
pub fn masked_text_matches(recorded: &str, live: &str) -> bool {
    // Every mask holds this word, so most texts need no scan.
    if live.len() > JSON_TEXT_BYTES || !recorded.contains("redacted") {
        return false;
    }
    let Read::Hidden(masks) = read(recorded, &Mode::Masks) else {
        return false;
    };
    let (recorded, live) = (recorded.as_bytes(), live.as_bytes());
    let (mut from, mut at) = (0, 0);
    for Hidden { start, end, .. } in &masks {
        let same = &recorded[from..*start];
        if !live.get(at..).is_some_and(|rest| rest.starts_with(same)) {
            return false;
        }
        let mut scanner = Scanner::new(live, Mode::Skip, at + same.len());
        if scanner.value(0, false).is_err() {
            return false;
        }
        (from, at) = (*end, scanner.at);
    }
    !masks.is_empty() && live.get(at..) == Some(&recorded[from..])
}

/// What one object holds for a card expiry (decision 197) and a bare name.
#[derive(Default)]
struct ObjectCard {
    /// A CVC name, or a card number name with a value.
    named: bool,
    scalars: Vec<std::ops::Range<usize>>,
    person: bool,
    /// The start of each card expiry (false) and bare name (true) value.
    again: Vec<(usize, bool)>,
}

struct Hidden {
    start: usize,
    end: usize,
    value: Value,
    /// A field rule or a person field hid it, not a secret name.
    field: bool,
}

enum Read {
    NotJson,
    Hidden(Vec<Hidden>),
    /// Text that looks like JSON and names a rule's key, but that is not
    /// valid or is over the size or depth limit.
    Unreadable,
}

/// What a scan collects.
#[derive(Clone, Copy)]
enum Mode<'a> {
    /// Any value under a field name, each string under a secret name.
    Rules(&'a [String]),
    Masks,
    /// Only the end of a value.
    Skip,
}

/// Only an object or a list can hold a key.
fn starts_json(text: &str) -> bool {
    let start = text.trim_start().as_bytes().first();
    matches!(start, Some(b'{' | b'['))
}

fn read(text: &str, mode: &Mode) -> Read {
    if !starts_json(text) {
        return Read::NotJson;
    }
    let quotes_a_field = || match mode {
        Mode::Rules(names) => names.iter().any(|n| text.contains(&format!("\"{n}\""))),
        Mode::Masks | Mode::Skip => false,
    };
    let mut scanner = Scanner::new(text.as_bytes(), *mode, 0);
    // The scan checks the structure and the depth: a full parse checks
    // numbers, literals, and escapes.
    let readable = text.len() <= JSON_TEXT_BYTES
        && scanner.document().is_ok()
        && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
    match (readable, quotes_a_field()) {
        (true, _) => {
            // A card expiry is found at the end of its object, after the
            // values that follow it.
            scanner.hidden.sort_by_key(|hidden| hidden.start);
            Read::Hidden(scanner.hidden)
        }
        // Text that looks like JSON and names a rule's key, but that is too
        // large, too deep, or not valid, can still hold a hidden value.
        (false, true) => Read::Unreadable,
        (false, false) => Read::NotJson,
    }
}

/// The text is not JSON, or it is over a limit.
struct Stop;

struct Scanner<'a> {
    bytes: &'a [u8],
    at: usize,
    mode: Mode<'a>,
    hidden: Vec<Hidden>,
}

impl<'a> Scanner<'a> {
    fn new(bytes: &'a [u8], mode: Mode<'a>, at: usize) -> Scanner<'a> {
        Scanner {
            bytes,
            at,
            mode,
            hidden: Vec::new(),
        }
    }

    fn document(&mut self) -> Result<(), Stop> {
        self.value(0, false)?;
        self.space();
        (self.at == self.bytes.len()).then_some(()).ok_or(Stop)
    }

    /// Reads one value. `secret` is true under a secret name.
    fn value(&mut self, depth: usize, secret: bool) -> Result<(), Stop> {
        self.space();
        match self.peek() {
            Some(b'{' | b'[') if depth >= JSON_TEXT_DEPTH => Err(Stop),
            Some(b'{') => self.object(depth + 1, secret),
            Some(b'[') => self.list(depth + 1, secret),
            Some(b'"') => {
                let start = self.at;
                self.string()?;
                let mask = |value: Value| value.as_str().is_some_and(is_masked);
                let masked =
                    matches!(self.mode, Mode::Masks) && self.decoded(start).is_some_and(mask);
                let secret = secret && matches!(self.mode, Mode::Rules(_));
                if masked || secret {
                    self.hide(start, false)?;
                }
                Ok(())
            }
            _ => self.scalar(),
        }
    }

    fn object(&mut self, depth: usize, secret: bool) -> Result<(), Stop> {
        self.at += 1;
        self.space();
        if self.eat(b'}') {
            return Ok(());
        }
        // Each card expiry value, hidden only when the object holds a card,
        // the span of each scalar, read for a card only then, and each bare
        // name, hidden only when the object holds a person.
        let mut object = ObjectCard::default();
        loop {
            self.space();
            let key_start = self.at;
            (self.peek() == Some(b'"')).then_some(()).ok_or(Stop)?;
            self.string()?;
            let key = self.decoded(key_start).ok_or(Stop)?;
            let key = key.as_str().unwrap_or_default();
            self.space();
            self.eat(b':').then_some(()).ok_or(Stop)?;
            self.space();
            let start = self.at;
            // A field rule or a person field hides the whole value (null
            // stays), so nothing inside it is collected again.
            let rules = matches!(self.mode, Mode::Rules(_));
            let rule = matches!(self.mode, Mode::Rules(names) if names.iter().any(|n| n == key));
            let field = rule || (rules && is_person_field(key));
            if field {
                self.hide_whole(depth)?;
            } else {
                self.value(depth, secret || (rules && is_secret_name(key)))?;
            }
            if rules {
                let null = self.bytes.get(start..self.at) == Some(b"null");
                object.person |= marks_person(key);
                (object.again).extend((!field && is_bare_name(key)).then_some((start, true)));
                match card_field(key) {
                    Some(CardField::Cvc) => object.named = true,
                    Some(CardField::Number) => object.named |= !null,
                    Some(CardField::Expiry) if !secret && !is_secret_name(key) => {
                        object.again.extend((!field).then_some((start, false)));
                    }
                    _ => {}
                }
                if matches!(self.bytes.get(start), Some(b'"' | b'-' | b'0'..=b'9')) {
                    object.scalars.push(start..self.at);
                }
            }
            self.space();
            if self.eat(b'}') {
                return self.finish(depth, object);
            }
            self.eat(b',').then_some(()).ok_or(Stop)?;
        }
    }

    /// Hides the value here as a field's whole value, unless it is null.
    fn hide_whole(&mut self, depth: usize) -> Result<(), Stop> {
        self.space();
        let start = self.at;
        let mut inner = Scanner::new(self.bytes, Mode::Skip, start);
        inner.value(depth, false)?;
        self.at = inner.at;
        if self.bytes.get(start..self.at) != Some(b"null") {
            self.hide(start, true)?;
        }
        Ok(())
    }

    /// Reads each card expiry value of `object` again as secret when the
    /// object holds a card (`holds_card`), and each bare name as a field
    /// when it holds a person. That read replaces what the first one hid.
    fn finish(&mut self, depth: usize, object: ObjectCard) -> Result<(), Stop> {
        let value = |span: &std::ops::Range<usize>| {
            let text = std::str::from_utf8(self.bytes.get(span.clone())?).ok()?;
            serde_json::from_str::<Value>(text).ok()
        };
        let scalars = || object.scalars.iter().filter_map(value);
        let expiry = object.again.iter().any(|(_, bare)| !bare);
        let card = expiry && (object.named || scalars().any(|v| is_card_value(&v)));
        let again = |bare: &bool| if *bare { object.person } else { card };
        for (start, bare) in object.again.into_iter().filter(|(_, bare)| again(bare)) {
            let mut inner = Scanner::new(self.bytes, self.mode, start);
            if bare {
                inner.hide_whole(depth)?;
            } else {
                inner.value(depth, true)?;
            }
            let end = inner.at;
            (self.hidden).retain(|hidden| hidden.start < start || hidden.start >= end);
            self.hidden.append(&mut inner.hidden);
        }
        Ok(())
    }

    fn list(&mut self, depth: usize, secret: bool) -> Result<(), Stop> {
        self.at += 1;
        self.space();
        if self.eat(b']') {
            return Ok(());
        }
        loop {
            self.value(depth, secret)?;
            self.space();
            if self.eat(b']') {
                return Ok(());
            }
            self.eat(b',').then_some(()).ok_or(Stop)?;
        }
    }

    fn string(&mut self) -> Result<(), Stop> {
        self.at = shape::string_end(self.bytes, self.at).ok_or(Stop)?;
        Ok(())
    }

    /// A number or a literal. The full parse in `read` checks its form.
    fn scalar(&mut self) -> Result<(), Stop> {
        let part = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.');
        let rest = self.bytes.get(self.at..).unwrap_or_default();
        let length = rest.iter().take_while(|b| part(b)).count();
        self.at += length;
        if length == 0 { Err(Stop) } else { Ok(()) }
    }

    /// The value that starts at `start` and ends here.
    fn decoded(&self, start: usize) -> Option<Value> {
        let text = std::str::from_utf8(self.bytes.get(start..self.at)?).ok()?;
        serde_json::from_str(text).ok()
    }

    fn hide(&mut self, start: usize, field: bool) -> Result<(), Stop> {
        let value = self.decoded(start).ok_or(Stop)?;
        let end = self.at;
        self.hidden.push(Hidden {
            start,
            end,
            value,
            field,
        });
        Ok(())
    }

    fn space(&mut self) {
        let rest = self.bytes.get(self.at..).unwrap_or_default();
        self.at += rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }
}

#[cfg(test)]
mod tests {
    use reproit_record::config::JsonPath;
    use reproit_record::limits::{JSON_TEXT_BYTES, JSON_TEXT_DEPTH};
    use reproit_record::{Body, Call, Capture, Effect, System, encode_capture};
    use serde::Serialize;
    use serde_json::{Value, json};

    use super::masked_text_matches;
    use crate::redact::Redactor;
    use crate::test_support::{capture_with, http_input};

    fn redactor(fields: &[&str]) -> Redactor {
        let fields = fields
            .iter()
            .map(|f| JsonPath::try_from((*f).to_owned()).unwrap());
        Redactor::with_test_key([7; 32], fields.collect())
    }

    fn cache(command: &str, args: Value) -> Call {
        let Value::Array(args) = args else {
            panic!("cache arguments are a list");
        };
        let command = command.into();
        Call::Cache { command, args }
    }

    /// The masked text of the cache `SET` of effect `index`.
    fn set_text(capture: &Capture, index: usize) -> String {
        match &capture.target.effects[index].call {
            Call::Cache { args, .. } => args[1].as_str().unwrap().to_owned(),
            other => panic!("not a cache call: {other:?}"),
        }
    }

    fn encoded(capture: &Capture) -> String {
        String::from_utf8(encode_capture(capture).unwrap()).unwrap()
    }

    /// The row as the Rust SDK's app writes it with `serde_json`.
    #[derive(Serialize)]
    struct Mug<'a> {
        id: i64,
        name: &'a str,
        price_cents: i64,
        stock: Option<i64>,
    }

    /// Trial 11: a `$.name` rule masked the name of a pg row, but the row
    /// cached as JSON text kept `"name":"Mug"` in clear, too short for the
    /// scrub. Replay gave the app the masked row, so its cache write
    /// differed from the recording. Now the masked text is the text that the
    /// replayed app writes, with `JSON.stringify` and with `serde_json`.
    #[test]
    fn a_field_rule_masks_a_value_inside_cached_json_text() {
        let select = Call::Database {
            system: System::Postgres,
            sql: "SELECT id, name, price_cents, stock FROM mugs WHERE id = $1".into(),
            params: vec![json!(1)],
        };
        let row = json!({"id": 1, "name": "Mug", "price_cents": 1200, "stock": null});
        let fields = json!([{"name": "id"}, {"name": "name"}]);
        let text = r#"{"id":1,"name":"Mug","price_cents":1200,"stock":null}"#;
        let effects = vec![
            Effect::new(0, cache("GET", json!(["mug:1"])), json!({"ok": null})),
            Effect::new(1, select, json!({"ok": {"rows": [row], "fields": fields}})),
            Effect::new(2, cache("SET", json!(["mug:1", text])), json!({"ok": "OK"})),
            Effect::new(3, cache("GET", json!(["mug:1"])), json!({"ok": text})),
        ];
        let input = http_input("GET", "/mugs/1", Value::Null);
        let redacted = redactor(&["$.name"]).redact(capture_with(input, effects, Value::Null));

        let mask = &redacted.target.effects[1].result["ok"]["rows"][0]["name"];
        let mask = mask.as_str().unwrap();
        assert!(mask.starts_with("redacted-"), "{mask}");
        // JSON.stringify of the masked row, in its column order.
        let node = format!(r#"{{"id":1,"name":"{mask}","price_cents":1200,"stock":null}}"#);
        let rust = Mug {
            id: 1,
            name: mask,
            price_cents: 1200,
            stock: None,
        };
        assert_eq!(set_text(&redacted, 2), node);
        assert_eq!(serde_json::to_string(&rust).unwrap(), node);
        assert_eq!(redacted.target.effects[3].result, json!({"ok": node}));
        assert!(!encoded(&redacted).contains("Mug"));
    }

    /// Only the value bytes change: the spacing, the key order, and the
    /// escapes of every other value stay. An escaped value and a number get
    /// the mask of the value, as in a row.
    #[test]
    fn only_the_hidden_value_bytes_change() {
        let text = "{ \"b\" : \"caf\\u00e9\",\n  \"name\" : \"Tom \\\"Big\\\" \\u00e9\", \"price\": 1200 }";
        let row = json!({"name": "Tom \"Big\" \u{e9}", "price": 1200});
        let select = Call::Database {
            system: System::Postgres,
            sql: "SELECT name, price FROM t".into(),
            params: vec![],
        };
        let effects = vec![
            Effect::new(0, select, json!({"ok": {"rows": [row]}})),
            Effect::new(1, cache("SET", json!(["k", text])), json!({"ok": "OK"})),
        ];
        let capture = capture_with(http_input("GET", "/x", Value::Null), effects, Value::Null);
        let redacted = redactor(&["$.name", "$.price"]).redact(capture);
        let row = &redacted.target.effects[0].result["ok"]["rows"][0];
        let (name, price) = (&row["name"], &row["price"]);
        let expected =
            format!("{{ \"b\" : \"caf\\u00e9\",\n  \"name\" : {name}, \"price\": {price} }}");
        assert_eq!(set_text(&redacted, 1), expected);
    }

    /// A secret name masks only strings inside JSON text. A body sent as
    /// text and a string in a JSON body are JSON text too. A text that is
    /// not JSON does not change.
    #[test]
    fn secret_names_and_bodies_inside_json_text() {
        let session = r#"{"session_token":"tok-123456","token_count":3}"#;
        let body = Body::Text {
            text: r#"{"name":"Ann","note":"hi"}"#.into(),
        };
        let post = Call::Http {
            method: "POST".into(),
            url: "http://crm.test/notes".into(),
            headers: vec![],
            body,
        };
        let empty = json!({"ok": {"status": 204, "headers": [], "body": {"kind": "empty"}}});
        let effects = vec![
            Effect::new(0, cache("SET", json!(["s", session])), json!({"ok": "OK"})),
            Effect::new(1, post, empty),
            Effect::new(
                2,
                cache("SET", json!(["t", "{name} is not JSON"])),
                json!({"ok": "OK"}),
            ),
        ];
        let message = json!({"payload": r#"{"name":"Bo"}"#});
        let capture = capture_with(http_input("POST", "/x", message), effects, Value::Null);
        let redacted = redactor(&["$.name"]).redact(capture);
        let text = set_text(&redacted, 0);
        assert!(text.ends_with(r#"","token_count":3}"#), "{text}");
        assert!(!text.contains("tok-123456"), "{text}");
        let Call::Http {
            body: Body::Text { text },
            ..
        } = &redacted.target.effects[1].call
        else {
            panic!("a text body");
        };
        assert!(text.starts_with(r#"{"name":"redacted-"#), "{text}");
        assert!(text.ends_with(r#"","note":"hi"}"#), "{text}");
        assert_eq!(set_text(&redacted, 2), "{name} is not JSON");
        let all = encoded(&redacted);
        assert!(!all.contains("Ann") && !all.contains(r#"\"Bo\""#), "{all}");
    }

    /// Text over the size or depth limit, or not valid, is masked whole when
    /// it names a rule's key (fail closed), and stays when it does not.
    #[test]
    fn json_text_limits_hold_at_and_beyond_their_bound() {
        let deep = |depth: usize, key: &str| {
            let open = "[".repeat(depth - 1);
            format!("{open}{{\"{key}\":\"Mug\"}}{}", "]".repeat(depth - 1))
        };
        let large = |bytes: usize, key: &str| {
            let start = format!("{{\"{key}\":\"Mug\",\"pad\":\"");
            format!("{start}{}\"}}", "x".repeat(bytes - start.len() - 2))
        };
        let texts = [
            deep(JSON_TEXT_DEPTH, "name"),
            deep(JSON_TEXT_DEPTH + 1, "name"),
            deep(JSON_TEXT_DEPTH + 1, "other"),
            large(JSON_TEXT_BYTES, "name"),
            large(JSON_TEXT_BYTES + 1, "name"),
            large(JSON_TEXT_BYTES + 1, "other"),
            r#"{"name":"Mug""#.to_owned(),
        ];
        assert_eq!(texts[3].len(), JSON_TEXT_BYTES);
        let effects = texts.iter().zip(0..).map(|(text, seq)| {
            Effect::new(seq, cache("SET", json!(["k", text])), json!({"ok": "OK"}))
        });
        let input = http_input("GET", "/x", Value::Null);
        let capture = capture_with(input, effects.collect(), Value::Null);
        let redacted = redactor(&["$.name"]).redact(capture);
        let set = |i| set_text(&redacted, i);
        let whole = |text: String| text.starts_with("redacted-") && text.len() < 64;
        assert!(
            set(0).starts_with('[') && set(0).contains("redacted-"),
            "read at the limit"
        );
        assert!(whole(set(1)), "masked whole");
        assert_eq!(set(2), texts[2]);
        assert!(
            set(3).starts_with(r#"{"name":"redacted-"#),
            "read at the limit"
        );
        assert!(whole(set(4)), "masked whole");
        assert_eq!(set(5), texts[5]);
        assert!(whole(set(6)), "not valid: masked whole");
    }

    /// A mask in recorded JSON text matches any live value at its place, so
    /// a hidden value that the app makes itself still replays.
    #[test]
    fn a_mask_in_json_text_matches_any_live_value() {
        let mask = redactor(&[]).mask("Mug");
        let recorded = format!(r#"{{"id":1,"name":"{mask}","n":[2]}}"#);
        assert!(masked_text_matches(
            &recorded,
            r#"{"id":1,"name":"Mug","n":[2]}"#
        ));
        assert!(masked_text_matches(
            &recorded,
            r#"{"id":1,"name":{"a":"b"},"n":[2]}"#
        ));
        assert!(!masked_text_matches(
            &recorded,
            r#"{"id":2,"name":"Mug","n":[2]}"#
        ));
        assert!(!masked_text_matches(
            &recorded,
            r#"{"id":1,"name":"Mug","n":[2]} "#
        ));
        assert!(
            !masked_text_matches(r#"{"id":1}"#, r#"{"id":1}"#),
            "no mask"
        );
    }

    /// The journal finds a rule's key inside JSON text in a string, which
    /// the scan for the plain key does not see, and masks its value.
    #[test]
    fn the_journal_masks_a_value_inside_cached_json_text() {
        let text = r#"{"id":1,"name":"Mug"}"#;
        let record = json!({
            "t": "effect", "id": "h1",
            "call": {"kind": "cache", "call": {"command": "SET", "args": ["mug:1", text]}},
            "result": {"ok": "OK"},
        });
        let redactor = redactor(&["$.name"]);
        let record = record.to_string();
        let written = redactor.journal(record.as_bytes(), false);
        let written = String::from_utf8(written.unwrap().into_owned()).unwrap();
        // A field rule's value is a subject, masked in its subject form.
        let mask = redactor.mask("mug");
        let expected = format!(r#"{{\"id\":1,\"name\":\"{mask}\"}}"#);
        assert!(written.contains(&expected), "{written}");
    }
}
