//! The scrub: each secret that the rules and the detector collected is
//! replaced with its mask in the rest of a capture or journal record.

use std::collections::{BTreeMap, BTreeSet};

use reproit_record::{Body, Call, Capture, EffectKind, Input, Outcome, digest};
use serde_json::Value;

use super::mask::mask_spans;
use super::{Redactor, each_leaf, each_text, is_masked, pii, without_schema};

/// Shorter values are not replaced inside other text: a short value such as
/// `1` or `true` would match unrelated text.
pub(super) const MIN_SCRUB_CHARS: usize = 4;

/// The SDKs cut an error message to this many characters.
const MESSAGE_CHARS: usize = 1_000;

#[derive(Default)]
pub(super) struct Secrets {
    pub(super) everywhere: BTreeSet<String>,
    /// Environment values. They are replaced only inside dependency calls
    /// and results, because a short value such as a bucket name can also be a
    /// word in a request path.
    pub(super) env: BTreeSet<String>,
    /// The mask hex of each value a field rule hid: the subject index.
    pub(super) subjects: BTreeSet<String>,
    /// The hex and UUID forms of the capture's random results, which replay
    /// needs raw and `keep` renews. So a secret equal to one (a session ID)
    /// stays raw too, or replay sees the raw value where the capture masks it.
    pub(super) random: BTreeSet<String>,
    /// The personal data that the detector found. Only these are replaced in
    /// SQL text, because an environment value can also be a table name.
    /// Each has its mask, so the scrub makes no second HMAC.
    pub(super) pii: BTreeMap<String, String>,
    /// A secret whose mask is not its own: the URL-encoded form of a value
    /// (`carol%40corp.io`) has the mask in the same form, and the raw text of
    /// a subject has the mask of its `subject_form`.
    pub(super) aliases: BTreeMap<String, String>,
}

impl Secrets {
    /// Adds a secret that is not a mask yet, to `env` when `env_only`.
    pub(super) fn add(&mut self, text: &str, env_only: bool) {
        if !text.is_empty() && !is_masked(text) && !self.random.contains(text) {
            let (env, everywhere) = (&mut self.env, &mut self.everywhere);
            (if env_only { env } else { everywhere }).insert(text.to_owned());
        }
    }

    pub(super) fn into_scrub(self, redactor: &Redactor) -> Scrub {
        let all: BTreeSet<&String> = self.everywhere.iter().chain(&self.env).collect();
        // An alias has its own mask, also when a rule added its text. Each
        // mask is made once, because an HMAC costs more than a small record.
        let made = |s: &String| {
            let known = self.aliases.get(s).or_else(|| self.pii.get(s)).cloned();
            known.unwrap_or_else(|| redactor.mask(s))
        };
        let secrets = all.iter().copied().chain(self.pii.keys());
        let masks: BTreeMap<&String, String> = secrets.map(|s| (s, made(s))).collect();
        let mask = |s: &String| masks.get(s).cloned().unwrap_or_else(|| made(s));
        let long = |s: &&String| s.chars().count() >= MIN_SCRUB_CHARS;
        let pairs = |mut set: Vec<&String>| {
            set.retain(|s| long(s) && !self.aliases.contains_key(*s));
            let pairs = set.into_iter().map(|s| (s.clone(), mask(s)));
            let aliases =
                (self.aliases.iter().filter(|(s, _)| long(s))).map(|(s, m)| (s.clone(), m.clone()));
            let mut pairs: Vec<(String, String)> = pairs.chain(aliases).collect();
            // Longer secrets first, so a secret that contains another one is
            // replaced whole.
            pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
            pairs
        };
        let digest_mask = |secret: &&String| (digest(secret.as_bytes()), mask(secret));
        Scrub {
            everywhere: pairs(self.everywhere.iter().collect()),
            in_effects: pairs(all.iter().copied().collect()),
            in_sql: pairs(self.pii.keys().collect()),
            digests: all.iter().map(digest_mask).collect(),
        }
    }
}

pub(super) struct Scrub {
    pub(super) everywhere: Vec<(String, String)>,
    in_effects: Vec<(String, String)>,
    in_sql: Vec<(String, String)>,
    /// Plain digests of secrets, as the SDK puts them in crypto calls.
    digests: BTreeMap<String, String>,
}

impl Scrub {
    pub(super) fn capture(&self, capture: &mut Capture) {
        for operation in capture.operations_mut() {
            operation.name = replace_all(&operation.name, &self.everywhere);
            self.input(&mut operation.input);
            self.outcome(&mut operation.outcome);
            for effect in &mut operation.effects {
                effect.parts_mut(|call, result| self.effect(call, result));
                effect.call_key = effect.call.key();
            }
        }
        self.outcome(&mut capture.expected);
    }

    pub(super) fn input(&self, input: &mut Input) {
        input_parts(input, &mut |part| self.write(part, &self.everywhere));
    }

    fn write(&self, part: Part, pairs: &[(String, String)]) {
        match part {
            Part::Text(text) => *text = replace_all(text, pairs),
            Part::Json(value) => scrub_value(value, pairs),
            Part::Sql(sql) => *sql = replace_all(sql, &self.in_sql),
        }
    }

    pub(super) fn outcome(&self, outcome: &mut Outcome) {
        let mut write = |part: Part| self.write(part, &self.everywhere);
        message_parts(&mut outcome.headers, &mut outcome.body, &mut write);
        outcome.body_digest = outcome.body.digest();
        self.error(outcome);
    }

    pub(super) fn error(&self, outcome: &mut Outcome) {
        // A message can hold a stack trace with home paths, and a kept check
        // is committed. The message is not part of the error identity.
        if let Some(error) = &mut outcome.error {
            // A container's home is often `/`, which must stay as it is.
            let home = (["HOME", "USERPROFILE"].iter()).find_map(|k| std::env::var(k).ok());
            let home = home.filter(|h| h.len() > 1).map(|h| (h, "~".to_owned()));
            // The SDK cuts a message at 1,000 characters (UTF-16 units in
            // Node), which can cut a secret or the home path in two: the start
            // left at the end goes. Only in a cut message, so the `timeout` of
            // `statement timeout` stays beside `timeout.x@corp.io` (trial 24).
            let was_cut = error.message.encode_utf16().count() >= MESSAGE_CHARS;
            for (value, with) in self.everywhere.iter().chain(&home) {
                let mut text = error.message.replace(value, with);
                let cut = |n: &usize| value.is_char_boundary(*n) && text.ends_with(&value[..*n]);
                if let Some(n) = (2..value.len()).rev().filter(|_| was_cut).find(cut) {
                    text.replace_range(text.len() - n.., with);
                }
                error.message = text;
            }
        }
    }

    pub(super) fn effect(&self, call: &mut Call, result: &mut Value) {
        let pairs = &self.in_effects;
        if !matches!(call.kind(), EffectKind::Random | EffectKind::Clock) {
            without_schema(call, result, |rows| scrub_value(rows, pairs));
        }
        if let Call::Crypto {
            input_digest,
            key_digest,
            ..
        } = call
        {
            for digest in [input_digest, key_digest] {
                if let Some(mask) = self.digests.get(digest.as_str()) {
                    digest.clone_from(mask);
                }
            }
        }
        call_parts(call, &mut |part| self.write(part, pairs));
    }
}

/// A text part of a record: what the detector reads and the scrub writes.
pub(super) enum Part<'a> {
    Text(&'a mut String),
    Json(&'a mut Value),
    /// SQL text, where only personal data is replaced.
    Sql(&'a mut String),
}

pub(super) fn input_parts(input: &mut Input, each: &mut dyn FnMut(Part)) {
    if let Some((path, headers, body)) = input.http_mut() {
        each(Part::Text(path));
        message_parts(headers, body, each);
    } else if let Input::Job { message } = input {
        each(Part::Json(message));
    }
}

pub(super) fn message_parts(
    headers: &mut [(String, String)],
    body: &mut Body,
    each: &mut dyn FnMut(Part),
) {
    for (_, value) in headers.iter_mut() {
        each(Part::Text(value));
    }
    match body {
        Body::Json { value } => each(Part::Json(value)),
        Body::Text { text } => each(Part::Text(text)),
        Body::Empty | Body::Base64 { .. } | Body::Digest { .. } => {}
    }
}

/// The text parts of a call. A crypto call holds only digests.
pub(super) fn call_parts(call: &mut Call, each: &mut dyn FnMut(Part)) {
    match call {
        Call::Http {
            url, headers, body, ..
        } => {
            each(Part::Text(url));
            message_parts(headers, body, each);
        }
        Call::Database { sql, .. } => each(Part::Sql(sql)),
        _ => {}
    }
    (call.params_mut().into_iter().flatten()).for_each(|param| each(Part::Json(param)));
}

/// Replaces each secret outside the masks in `text`, also the masks that an
/// earlier pair put there: a mask whose hex holds a short secret stays whole.
pub(super) fn replace_all(text: &str, pairs: &[(String, String)]) -> String {
    pairs.iter().fold(text.to_owned(), |out, (secret, mask)| {
        if !out.contains(secret.as_str()) {
            return out;
        }
        let (mut done, mut from) = (String::with_capacity(out.len()), 0);
        for span in mask_spans(&out) {
            done.push_str(&out[from..span.start].replace(secret, mask));
            done.push_str(&out[span.clone()]);
            from = span.end;
        }
        done.push_str(&out[from..].replace(secret, mask));
        done
    })
}

/// Replaces each `(old, new)` text pair in every string of `value`, also in a typed value: `keep`
/// gives each random value a fresh one, and an `ObjectId` holds random bytes.
pub fn replace_texts(value: &mut Value, pairs: &[(String, String)]) {
    each_text(value, &mut |text| *text = replace_all(text, pairs));
}

/// Replaces each `(old, new)` text pair in every string of `value`, and a
/// card number that is a JSON number with the mask of its digits (a string).
/// A typed date, time, bytes, or ID stays whole (decision 249).
pub fn scrub_value(value: &mut Value, pairs: &[(String, String)]) {
    each_leaf(value, true, &mut |leaf| match leaf {
        Value::String(text) => *text = replace_all(text, pairs),
        Value::Number(number) => {
            let text = pii::card_number(number);
            let pair = text.and_then(|text| pairs.iter().find(|(secret, _)| *secret == text));
            _ = pair.map(|(_, mask)| *leaf = Value::String(mask.clone()));
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use reproit_record::config::JsonPath;
    use reproit_record::{Effect, ErrorIdentity};
    use serde_json::json;

    use super::*;
    use crate::test_support::{capture_with, http_input};

    fn redactor() -> Redactor {
        let fields = ["$.email", "$.password", "$.token"]
            .map(|path| JsonPath::try_from(path.to_owned()).unwrap())
            .to_vec();
        Redactor::with_test_key([7; 32], fields)
    }

    fn error(message: String) -> ErrorIdentity {
        ErrorIdentity {
            error_type: "error_log".into(),
            frame: "server.js:1".into(),
            route: "GET /x".into(),
            function: String::new(),
            message,
        }
    }

    fn with_token(token: &str) -> reproit_record::Capture {
        let mut capture = capture_with(http_input("GET", "/x", Value::Null), vec![], Value::Null);
        capture.target.input = Input::Http {
            method: "GET".into(),
            path: "/x".into(),
            headers: vec![("authorization".into(), format!("Bearer {token}"))],
            body: Body::Empty,
        };
        capture
    }

    /// Regression (step 12 trial): a logged Prisma error put home paths and
    /// could put a secret into the message of a kept check.
    #[test]
    fn error_messages_lose_home_paths_and_secrets() {
        let Ok(home) = std::env::var("HOME") else {
            return;
        };
        let token = "tok-1234567890";
        let mut capture = with_token(token);
        let message = format!("failed {token} at {home}/app/node_modules/x.js");
        capture.expected.error = Some(error(message));
        let error = redactor().redact(capture).expected.error.unwrap();
        assert!(
            !error.message.contains(&home) && !error.message.contains(token),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("at ~/app/node_modules/x.js"),
            "{}",
            error.message
        );
    }

    /// Regression (step 12 trial 3): the SDK cut a message inside a
    /// `file://` URL of the home path, and the start of the path stayed.
    #[test]
    fn a_message_cut_inside_a_home_path_or_secret_loses_the_start() {
        let Ok(home) = std::env::var("HOME") else {
            return;
        };
        let token = "tok-1234567890";
        let cut_home = &home[..home.len().min(4)];
        for (tail, kept) in [
            (format!("at file://{cut_home}"), "at file://~"),
            ("x tok-12".to_owned(), "x "),
        ] {
            let mut capture = with_token(token);
            // The SDK cut the message at its limit of 1,000 characters.
            let pad = " ".repeat(MESSAGE_CHARS - tail.chars().count());
            capture.expected.error = Some(error(format!("{pad}{tail}")));
            let message = redactor().redact(capture).expected.error.unwrap().message;
            assert!(
                message[pad.len()..].starts_with(kept) && !message.contains("tok-1"),
                "{message}"
            );
            assert!(
                !message.contains(cut_home) || cut_home.len() < 2,
                "{message}"
            );
        }
    }

    /// Regression (trial 24): a whole message kept the word `timeout`, though
    /// the email `timeout.trial@example.test` of the request starts with it.
    #[test]
    fn a_whole_message_keeps_a_word_that_starts_a_secret() {
        let body = json!({"email": "timeout.trial@example.test"});
        let message = "canceling statement due to statement timeout".to_owned();
        let mut capture = capture_with(http_input("POST", "/customers", body), vec![], Value::Null);
        capture.expected.error = Some(error(message.clone()));
        let redacted = redactor().redact(capture);
        assert_eq!(redacted.expected.error.unwrap().message, message);
        let body = serde_json::to_string(&redacted.target.input).unwrap();
        assert!(!body.contains("timeout.trial"), "{body}");
    }

    #[test]
    fn env_values_are_not_replaced_in_request_paths() {
        let input = http_input("GET", "/todos/1/attachments", Value::Null);
        let effects = vec![
            Effect::new(
                0,
                // Only a secret env value is scrubbed (decision 208).
                Call::Env {
                    name: "S3_SECRET".into(),
                },
                json!({"ok": {"value": "attachments"}}),
            ),
            Effect::new(
                1,
                Call::Http {
                    method: "GET".into(),
                    url: "http://s3.local/attachments/k".into(),
                    headers: vec![],
                    body: Body::Empty,
                },
                json!({"ok": {"status": 200}}),
            ),
        ];
        let redacted = redactor().redact(capture_with(input, effects, Value::Null));
        let Input::Http { path, .. } = &redacted.target.input else {
            panic!("http input expected");
        };
        assert_eq!(path, "/todos/1/attachments");
        let Call::Http { url, .. } = &redacted.target.effects[1].call else {
            panic!("http call expected");
        };
        assert!(!url.contains("/attachments/"), "{url}");
    }

    /// Regression (flaky `a_kept_check_holds_no_card_expiry_or_cvc`): with a
    /// random key, the mask of one value could hold a short secret such as
    /// the CVC `9876` in its hex. The scrub replaced it there, so the mask
    /// was no mask. Now no secret is replaced inside a mask of any form.
    #[test]
    fn the_scrub_leaves_each_mask_whole() {
        let redactor = redactor();
        let bcrypt = format!("$2b$10${}", "a".repeat(53));
        let argon2 = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNo";
        for value in [
            "12/30",
            "x@y.io",
            "https://u:p@h.io",
            bcrypt.as_str(),
            argon2,
        ] {
            let mask = redactor.mask(value);
            assert!(is_masked(&mask), "{mask}");
            // The part with the hex: a URL mask also has the fake `redacted` user.
            let hex = mask
                .split("redacted")
                .skip(1)
                .find(|part| part.len() > 24)
                .unwrap();
            for at in [1, 9, 20] {
                let secret = &hex[at..at + 4];
                let pairs = [
                    (secret.to_owned(), "S".to_owned()),
                    ("raw".into(), mask.clone()),
                ];
                let text = format!("{secret} raw {mask}");
                let out = replace_all(&text, &pairs);
                assert_eq!(out, format!("S {mask} {mask}"), "{secret}");
            }
        }
    }

    /// Regression (decision 249): `keep` replaces a random value inside an
    /// `ObjectId`, which the redaction scrub leaves whole.
    #[test]
    fn keep_replaces_inside_a_typed_value_and_the_scrub_does_not() {
        let pairs = [("0123456789".to_owned(), "abcdefabcd".to_owned())];
        let mut value = json!({"_id": {"$oid": "65a1b2c30123456789d0e1f2"}});
        scrub_value(&mut value, &pairs);
        assert_eq!(value["_id"]["$oid"], json!("65a1b2c30123456789d0e1f2"));
        replace_texts(&mut value, &pairs);
        assert_eq!(value["_id"]["$oid"], json!("65a1b2c3abcdefabcdd0e1f2"));
    }
}
