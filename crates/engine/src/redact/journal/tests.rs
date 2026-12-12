use std::borrow::Cow;

use reproit_record::config::JsonPath;
use reproit_record::digest;
use reproit_record::effect::SECRET_HEADERS;
use reproit_record::limits::JOURNAL_SECRETS;
use serde_json::{Value, json};

use super::{Found, HASH_BITS, Patterns, Redactor};

trait Snapshot {
    fn journal_patterns(&self) -> Vec<String>;
}

impl Snapshot for Redactor {
    /// Each scan pattern that the journal now has.
    fn journal_patterns(&self) -> Vec<String> {
        let journaled = self.journaled.read().unwrap();
        journaled.patterns.meaning.keys().cloned().collect()
    }
}

fn redactor() -> Redactor {
    let fields = ["$.email", "$.password", "$.token"]
        .map(|path| JsonPath::try_from(path.to_owned()).unwrap())
        .to_vec();
    Redactor::with_test_key([7; 32], fields)
}

fn effect(kind: &str, call: Value, result: Value) -> String {
    let mut record = json!({"t": "effect", "id": "h1", "call": {"kind": kind}});
    (record["call"]["call"], record["result"]) = (call, result);
    record.to_string()
}

/// Regression (step 12 crash test): an environment value that is also a
/// table name (`S3_BUCKET=attachments`) is masked in parameters but not
/// in SQL text, as in capture redaction, so a journal capture replays.
#[test]
fn sql_text_keeps_an_environment_value() {
    let redactor = redactor();
    let env = effect(
        "env",
        json!({"name": "S3_SECRET"}),
        json!({"ok": {"value": "attachments"}}),
    );
    redactor.journal(env.as_bytes(), true).unwrap();
    let sql = "CREATE TABLE IF NOT EXISTS attachments (id bigint)";
    let query = effect(
        "database",
        json!({"sql": sql, "params": ["attachments"]}),
        json!({"ok": {"rows": []}}),
    );
    for force in [false, true] {
        let out: Value =
            serde_json::from_slice(&redactor.journal(query.as_bytes(), force).unwrap()).unwrap();
        assert_eq!(out["call"]["call"]["sql"], sql, "force {force}");
        assert!(
            crate::redact::is_masked(out["call"]["call"]["params"][0].as_str().unwrap()),
            "force {force}"
        );
    }
}

/// Regression (decision 189): the app reads its port from the
/// environment, and each request has the port in its Host header. A
/// secret of digits made each request record parse, also where the port
/// stays. Inside an effect the port is still masked. Since decision 208
/// only a secret is masked, so the digits are under a secret name.
#[test]
fn an_environment_number_outside_an_effect_needs_no_parse() {
    let redactor = redactor();
    let port = effect(
        "env",
        json!({"name": "PORT_SECRET"}),
        json!({"ok": {"value": "18292"}}),
    );
    redactor.journal(port.as_bytes(), true).unwrap();
    let begin = json!({"t": "begin", "id": "h1", "name": "GET /todos", "parent": null,
        "input": {"kind": "http", "input": {"method": "GET", "path": "/todos",
        "headers": [["host", "127.0.0.1:18292"]], "body": {"encoding": "empty"}}}})
    .to_string();
    let out = redactor.journal(begin.as_bytes(), false).unwrap();
    assert!(matches!(out, Cow::Borrowed(_)), "the record was parsed");
    let parsed = redactor.journal(begin.as_bytes(), true).unwrap();
    let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
    assert_eq!(value(&out), value(&parsed), "the parse keeps the port too");
    let query = effect(
        "database",
        json!({"sql": "SELECT $1", "params": ["18292"]}),
        json!({"ok": {"rows": []}}),
    );
    let out = redactor.journal(query.as_bytes(), false).unwrap();
    let text = std::str::from_utf8(&out).unwrap();
    assert!(!text.contains("18292"), "{text}");
    assert!(text.contains(&redactor.mask("18292")), "{text}");
}

/// Decision 209: the Node.js SDK writes an outbound HTTP record scanned,
/// not always parsed. Secrets the journal has not seen, in secret headers
/// (in any case), a secret body key, a set-cookie, a secret query name,
/// and a token key in the answer, are still masked, as a parse masks them.
#[test]
fn a_scanned_http_record_masks_new_secrets_as_a_parse_does() {
    let redactor = redactor();
    let call = json!({"method": "POST", "url": "http://pay.test/c?api_key=q-key-1a2b3c4d",
        "headers": [["Authorization", "Bearer h-bearer-5a6b7c8d"],
            ["cookie", "sid=h-cookie-1e2f3a4b"], ["x-api-key", "h-api-key-9c8d7e6f"]],
        "body": {"encoding": "json", "value": {"amount": 5, "apiKey": "b-key-3c4d5e6f"}}});
    let result = json!({"ok": {"status": 200, "headers": [["content-type", "application/json"],
        ["set-cookie", "session=r-cookie-7a8b9c0d; HttpOnly"]],
        "body": {"encoding": "json", "value": {"accessToken": "r-token-2b3c4d5e"}}}});
    let json = effect("http", call, result);
    let out = redactor.journal(json.as_bytes(), false).unwrap();
    let parsed = redactor.journal(json.as_bytes(), true).unwrap();
    assert_eq!(out.as_ref(), parsed.as_ref());
    let text = std::str::from_utf8(&out).unwrap();
    for secret in [
        "q-key",
        "h-bearer",
        "h-cookie",
        "h-api-key",
        "b-key",
        "r-cookie",
        "r-token",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    // A plain call with no secret is written as it is, with no parse.
    let plain = effect(
        "http",
        json!({"method": "GET", "url": "http://pay.test/status/7", "headers": [],
            "body": {"encoding": "empty"}}),
        json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "json",
            "value": {"paid": false}}}}),
    );
    let out = redactor.journal(plain.as_bytes(), false).unwrap();
    assert!(matches!(out, Cow::Borrowed(_)));
    // Names that `is_secret_name` finds with no other hit: a dot
    // between the parts of a word, and `sid` as a whole name.
    for (name, secret) in [("private.key", "p-key-4d5e6f7a"), ("sid", "s-id-8b9c0d1e")] {
        let value = json!({"ok": {"status": 200, "headers": [],
            "body": {"encoding": "json", "value": {name: secret}}}});
        let call = json!({"method": "GET", "url": "http://pay.test/", "headers": [],
            "body": {"encoding": "empty"}});
        let json = effect("http", call, value);
        let out = redactor.journal(json.as_bytes(), false).unwrap();
        let text = std::str::from_utf8(&out).unwrap();
        assert!(!text.contains(secret), "{name} leaked: {text}");
    }
}

/// Records in the order an SDK journals them, with the request body as
/// the Node.js SDK writes it (raw base64).
#[test]
fn journal_records_are_redacted_with_the_capture_masks() {
    use base64::Engine as _;
    let redactor = redactor();
    let (token, email, password) = ("tok-auth-9f8e7d", "alice@corp.io", "env-pw-5ecret");
    let body = json!({"email": email, "password": "hunter22"}).to_string();
    let raw = base64::engine::general_purpose::STANDARD.encode(body);
    let begin = json!({"t": "begin", "id": "h1", "name": "POST /login", "parent": null,
        "input": {"kind": "http", "input": {"method": "POST", "path": "/login",
        "headers": [["authorization", format!("Bearer {token}")]],
        "body": {"raw": raw, "content_type": "application/json"}}}});
    let url = format!("postgres://app:{password}@db/x");
    let (token_digest, key_digest) = (digest(token.as_bytes()), digest(password.as_bytes()));
    let records = [
        (begin.to_string(), true),
        (
            effect(
                "env",
                json!({"name": "DATABASE_URL"}),
                json!({"ok": {"value": url}}),
            ),
            true,
        ),
        (
            effect(
                "database",
                json!({"sql": "SELECT 1", "params": [email]}),
                json!({"ok": {"rows": [{"id": 1, "email": email}]}}),
            ),
            false,
        ),
        (
            effect(
                "cache",
                json!({"command": "GET", "args": [format!("session:{token}")]}),
                json!({"ok": null}),
            ),
            false,
        ),
        (
            effect(
                "crypto",
                json!({"op": "jwt_verify", "input_digest": token_digest,
                "key_digest": key_digest}),
                json!({"ok": true}),
            ),
            false,
        ),
        (
            json!({"t": "end", "id": "h1", "status": 500, "error": {"error_type": "E",
                "frame": "", "route": "POST /login", "message": format!("bad {token}")}})
            .to_string(),
            false,
        ),
    ];
    let mut written = String::new();
    for (json, force) in records {
        let out = redactor.journal(json.as_bytes(), force).unwrap();
        // Masking a mask changes nothing, so a crash capture made from the
        // journal is redacted again with the same result.
        assert_eq!(
            redactor.journal(&out, force).unwrap().as_ref(),
            out.as_ref()
        );
        // The bytes replacement gives what the parse gives.
        let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        let parsed = redactor.journal(json.as_bytes(), true).unwrap();
        assert_eq!(value(&out), value(&parsed), "{json}");
        written.push_str(std::str::from_utf8(&out).unwrap());
    }
    for secret in [
        token,
        email,
        "hunter22",
        password,
        &token_digest,
        &key_digest,
    ] {
        assert!(!written.contains(secret), "{secret} leaked: {written}");
    }
    for secret in [token, email, password, url.as_str()] {
        let mask = redactor.mask(secret);
        assert!(written.contains(&mask), "no {mask} in {written}");
    }
    let clock = effect("clock", json!({"source": "wall"}), json!({"ok": 5}));
    let unchanged = redactor.journal(clock.as_bytes(), false);
    assert!(matches!(unchanged, Some(Cow::Borrowed(_))));
}

/// Regression (step 13 adoption trial): secret names, a signed token,
/// and a field rule's query parameter reached the journal in clear.
#[test]
fn journal_records_lose_secret_names_and_signed_tokens() {
    let redactor = redactor();
    let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI3In0.c2lnbmF0dXJl";
    // A Node.js name is the request line, with its query.
    let path = "/me?access_token=qs_SECRET_token_abc123&email=bob%40corp.io";
    let begin = json!({"t": "begin", "id": "h1", "name": format!("GET {path}"),
        "parent": null, "input": {"kind": "http", "input": {"method": "GET", "path": path,
        "headers": [["X-Access-Token", "hdr_SECRET_xaccess_999"]],
        "body": {"encoding": "empty"}}}});
    let records = [
        (begin.to_string(), false),
        (
            effect(
                "database",
                json!({"sql": "SELECT * FROM users", "params": []}),
                json!({"ok": {"rows": [{"passwordHash": "$2b$10$hashhash", "id": 1}]}}),
            ),
            false,
        ),
        // The SDKs force a crypto record.
        (
            effect(
                "crypto",
                json!({"op": "jwt_sign", "input_digest": "sha256:00",
                    "key_digest": "sha256:01"}),
                json!({"ok": {"output": token}}),
            ),
            true,
        ),
        (
            effect(
                "cache",
                json!({"command": "SET", "args": [format!("jwt:{token}"), "1"]}),
                json!({"ok": "OK"}),
            ),
            false,
        ),
    ];
    let mut written = String::new();
    for (json, force) in records {
        let out = redactor.journal(json.as_bytes(), force).unwrap();
        assert_eq!(
            redactor.journal(&out, force).unwrap().as_ref(),
            out.as_ref()
        );
        written.push_str(std::str::from_utf8(&out).unwrap());
    }
    for secret in [
        "qs_SECRET_token_abc123",
        "bob%40corp.io",
        "hdr_SECRET_xaccess_999",
        "hashhash",
        token,
    ] {
        assert!(!written.contains(secret), "{secret} leaked: {written}");
    }
    assert!(written.contains(&redactor.mask(token)), "{written}");
}

/// A secret with the text of a rule's pattern (the password `password`)
/// is forgotten at the bound, and the rule's pattern stays.
#[test]
fn a_forgotten_secret_leaves_the_rule_patterns() {
    let redactor = redactor();
    let begin = |token: &str| {
        json!({"t": "begin", "id": "h1", "name": "GET /", "parent": null,
            "input": {"kind": "http", "input": {"method": "GET", "path": "/",
            "headers": [["authorization", format!("Bearer {token}")]],
            "body": {"encoding": "empty"}}}})
        .to_string()
    };
    for index in 0..=JOURNAL_SECRETS {
        let token = if index == 0 {
            "password".to_owned()
        } else {
            format!("t-{index:05}")
        };
        redactor.journal(begin(&token).as_bytes(), true);
    }
    assert!(redactor.journal_patterns().contains(&"password".to_owned()));
    let row = effect(
        "database",
        json!({"sql": "SELECT 1", "params": []}),
        json!({"ok": {"rows": [{"password": "hunter2-pw"}]}}),
    );
    let out = redactor.journal(row.as_bytes(), false).unwrap();
    assert!(!std::str::from_utf8(&out).unwrap().contains("hunter2-pw"));
}

/// Regression (trial 15) and decision 197: with no forced parse, the
/// scan finds each CVC name and each card, so a card expiry next to one
/// is masked in a JSON body, a query, and a form body. An expiry with
/// no card next to it stays, as a JWT `exp` claim does.
#[test]
fn journal_records_lose_card_expiry_and_cvc() {
    let card = "4242424242424242";
    for name in [
        "exp",
        "expiry",
        "exp_month",
        "exp_year",
        "cvc",
        "cvv2",
        "cardExp",
    ] {
        // A new one for each name: a masked CVC is a known secret later.
        let redactor = redactor();
        let begin = |path: String, value: Value| {
            json!({"t": "begin", "id": "h1", "name": "POST /pay", "parent": null,
                "input": {"kind": "http", "input": {"method": "POST", "path": path,
                "headers": [], "body": {"encoding": "json", "value": value}}}})
            .to_string()
        };
        let body = json!({"card": {"cvc": "1", name: 2031},
            "pay": {"number": card, name: "12/30"}, "jwt": {name: 1_735_689_600}});
        let form = effect(
            "http",
            json!({"method": "POST", "url": "https://pay.test/v1", "headers": [],
                "body": {"encoding": "text",
                "text": format!("card%5Bcvc%5D=1&card%5B{name}%5D=0230")}}),
            json!({"ok": {"status": 200, "headers": [], "body": {"encoding": "empty"}}}),
        );
        let query = format!("/pay?number={card}&{name}=0130");
        for record in [begin(query, body), form] {
            let out = redactor.journal(record.as_bytes(), false).unwrap();
            let out = std::str::from_utf8(&out).unwrap();
            for clear in ["0130", "12/30", "0230", "2031", card] {
                assert!(!out.contains(clear), "{name} {clear}: {out}");
            }
            let cvc = name.starts_with("cv");
            assert!(
                cvc || out.contains("1735689600") || !out.contains("jwt"),
                "{out}"
            );
        }
        let alone = begin(format!("/x?{name}=0330"), json!({"cache": {name: "0330"}}));
        let out = redactor.journal(alone.as_bytes(), false).unwrap();
        let out = std::str::from_utf8(&out).unwrap();
        assert_eq!(
            out.contains("0330"),
            !name.starts_with("cv"),
            "{name}: {out}"
        );
    }
}

#[test]
fn journal_secrets_hold_at_and_beyond_their_bound() {
    assert_eq!(JOURNAL_SECRETS, 4_096);
    let redactor = redactor();
    let begin = |token: &str| {
        json!({"t": "begin", "id": "h1", "name": "GET /", "parent": null,
            "input": {"kind": "http", "input": {"method": "GET", "path": "/",
            "headers": [["authorization", format!("Bearer {token}")]],
            "body": {"encoding": "empty"}}}})
        .to_string()
    };
    let cache = |text: &str| {
        effect(
            "cache",
            json!({"command": "GET", "args": [text]}),
            json!({"ok": null}),
        )
    };
    let changed = |json: String| {
        matches!(
            redactor.journal(json.as_bytes(), false),
            Some(Cow::Owned(_))
        )
    };
    let env = effect(
        "env",
        json!({"name": "API_KEY"}),
        json!({"ok": {"value": "env-key-01"}}),
    );
    redactor.journal(env.as_bytes(), true);
    // The patterns are the rules' patterns, and the environment value
    // with its digest.
    let first = redactor.journal_patterns();
    let rules = self::redactor().journal_patterns();
    assert!(SECRET_HEADERS.len() + 3 < rules.len());
    assert_eq!(first.len(), rules.len() + 2, "{first:?}");
    // No secret has a secret word, which would make every record parse.
    for index in 0..JOURNAL_SECRETS - 1 {
        redactor.journal(begin(&format!("tk-{index:05}")).as_bytes(), true);
    }
    assert!(
        changed(cache("tk-00000")),
        "at the bound every secret is known"
    );
    redactor.journal(begin("tk-extra").as_bytes(), true);
    assert!(
        !changed(cache("tk-00000")),
        "beyond it the oldest request secret goes"
    );
    assert!(changed(cache("tk-00001")) && changed(cache("tk-extra")));
    assert!(changed(cache("env-key-01")), "an environment secret stays");
    let patterns = redactor.journal_patterns();
    assert!(!patterns.contains(&"tk-00000".to_owned()), "{patterns:?}");
    assert!(patterns.contains(&"tk-extra".to_owned()));
}

/// The frame of a record names its subject masks, so the index finds a
/// sealed crash (decision 176). A secret's mask is no subject, and masks
/// with a key per process name none, as in capture redaction.
#[test]
fn journal_subjects_are_the_subject_masks_of_the_record() {
    let rules = reproit_record::config::Redact {
        fields: vec![JsonPath::try_from("$.email".to_owned()).unwrap()],
        ..reproit_record::config::Redact::default()
    };
    let key = super::super::checked_key(&[9; 32]).ok();
    let keyed = Redactor::with_key(rules.clone(), key);
    let begin = |email: &str| {
        let body = json!({"email": email, "token": "tk-secret-1", "note": "x"});
        let input = crate::test_support::http_input("POST", "/a", body);
        json!({"t": "begin", "id": "h1", "name": "POST /a", "parent": null, "input": input})
            .to_string()
    };
    let record = begin("carol@corp.io");
    let out = keyed
        .journal(record.as_bytes(), false)
        .unwrap()
        .into_owned();
    let mask = keyed.mask("carol@corp.io");
    let hex = super::super::mask_hex(&mask).unwrap();
    let subjects = keyed.journal_subjects(&out);
    assert_eq!(subjects.iter().map(hex::encode).collect::<Vec<_>>(), [hex]);
    // A known subject replaced with no parse is still named.
    let again = keyed
        .journal(record.as_bytes(), false)
        .unwrap()
        .into_owned();
    assert_eq!(keyed.journal_subjects(&again), subjects);
    assert_eq!(
        keyed.journal_subjects(b"{\"t\":\"end\"}"),
        Vec::<[u8; 16]>::new()
    );
    let process = Redactor::with_key(rules, None);
    let out = process
        .journal(record.as_bytes(), false)
        .unwrap()
        .into_owned();
    assert_eq!(process.journal_subjects(&out), Vec::<[u8; 16]>::new());
}

/// Decision 196: an email or phone number that only its shape masks is a
/// subject in the clear frame too, so `remove --subject` finds a sealed
/// crash by the email or phone the user types.
#[test]
fn journal_subjects_include_shape_masked_emails_and_phone_numbers() {
    let key = super::super::checked_key(&[9; 32]).ok();
    let keyed = Redactor::with_key(reproit_record::config::Redact::default(), key);
    let body = json!({"note": "write to Erin@Corp.io or call (212) 555-0199"});
    let input = crate::test_support::http_input("POST", "/a", body);
    let record =
        json!({"t": "begin", "id": "h1", "name": "POST /a", "parent": null, "input": input})
            .to_string();
    let out = keyed
        .journal(record.as_bytes(), false)
        .unwrap()
        .into_owned();
    let text = String::from_utf8_lossy(&out);
    assert!(
        !text.contains("Corp.io") && !text.contains("555-0199"),
        "{text}"
    );
    let mut found: Vec<String> = keyed
        .journal_subjects(&out)
        .iter()
        .map(hex::encode)
        .collect();
    found.sort();
    let typed = ["erin@corp.io", "+1 212 555 0199"].map(|value| keyed.mask(value));
    let mut want = typed.map(|mask| super::super::mask_hex(&mask).unwrap().to_owned());
    want.sort();
    assert_eq!(found, want);
}

/// Regression (decision 209): every digest starts `sha256:`, so all
/// known secrets were in one bucket, and each scan and forgotten secret
/// compared thousands. They spread over buckets, and each is still found
/// at the start of the bytes, after it, and no more once forgotten.
#[test]
fn secrets_with_one_start_spread_over_buckets_and_are_found() {
    let mut patterns = Patterns {
        starts: vec![0; 1 << (HASH_BITS - 3)],
        ..Patterns::default()
    };
    let texts: Vec<String> = (0..JOURNAL_SECRETS)
        .map(|n| digest(format!("buyer{n}@example.test").as_bytes()))
        .collect();
    for text in &texts {
        patterns.insert(text.clone(), Found::Secret(text.clone()));
    }
    assert!(patterns.buckets.values().all(|bucket| bucket.len() <= 2));
    let hits = |bytes: &str, patterns: &Patterns| {
        let mut found = Vec::new();
        patterns.search(bytes.as_bytes(), |(at, pattern, _)| {
            found.push((at, pattern.to_owned()));
        });
        found
    };
    assert_eq!(hits(&texts[7], &patterns), [(0, texts[7].clone())]);
    let line = format!("\"{}\"", texts[JOURNAL_SECRETS - 1]);
    assert_eq!(
        hits(&line, &patterns),
        [(1, texts[JOURNAL_SECRETS - 1].clone())]
    );
    patterns.remove(&texts[7]);
    assert_eq!(hits(&texts[7], &patterns), []);
}

/// Decision 246: a record whose only personal data is an email that an
/// earlier record taught the journal needs no parse, and gets the mask that
/// a parse gives. An email in SQL text, or one not known, still parses.
#[test]
fn a_known_email_is_substituted_as_a_parse_masks_it() {
    let redactor = redactor();
    let email = "buyer7@example.test";
    let begin = json!({"t": "begin", "id": "h1", "name": "POST /checkout", "parent": null,
        "input": {"kind": "job", "input": {"message": {"email": email}}}});
    redactor
        .journal(begin.to_string().as_bytes(), false)
        .unwrap();
    let insert = effect(
        "database",
        json!({"sql": "INSERT INTO orders (email) VALUES ($1)", "params": [email]}),
        json!({"ok": {"rows_affected": 1}}),
    );
    let quick = redactor.journal(insert.as_bytes(), false).unwrap();
    let parsed = redactor.journal(insert.as_bytes(), true).unwrap();
    let mask = |out: &[u8]| -> Value { serde_json::from_slice(out).unwrap() };
    assert_eq!(
        mask(&quick)["call"]["call"]["params"],
        mask(&parsed)["call"]["call"]["params"]
    );
    assert!(!String::from_utf8_lossy(&quick).contains(email));
    let journaled = redactor.journaled.read().unwrap();
    let (hits, _) = journaled.scan(insert.as_bytes());
    assert!(journaled.known_pii(insert.as_bytes(), &hits));
    let in_sql = effect(
        "database",
        json!({"sql": format!("SELECT '{email}'"), "params": []}),
        json!({}),
    );
    let (hits, _) = journaled.scan(in_sql.as_bytes());
    assert!(!journaled.known_pii(in_sql.as_bytes(), &hits));
    let other = insert.replace("buyer7", "buyer8");
    let (hits, _) = journaled.scan(other.as_bytes());
    assert!(!journaled.known_pii(other.as_bytes(), &hits));
}

/// The bench of decision 337: each request verified a JWT whose claims hold a
/// session id under `sid`, a secret name, and every such record was parsed.
/// A secret name as an object key, whose string value a parse already
/// taught the journal, needs no parse and gets the mask that a parse gives.
/// The same name at another place, or with a new value, still parses.
#[test]
fn a_known_secret_under_a_secret_name_key_is_substituted_as_a_parse_masks_it() {
    let redactor = redactor();
    let sid = "aec75389-4e4b-4feb-adc0-a41a7dbd8ff0";
    let verify = |claims: Value| {
        let call =
            json!({"op": "jwt_verify", "input_digest": "sha256:00", "key_digest": "sha256:01"});
        effect("crypto", call, json!({"ok": {"claims": claims}}))
    };
    let first = verify(json!({"exp": 1, "sid": sid, "sub": "1"}));
    let taught = redactor.journal(first.as_bytes(), false).unwrap();
    assert!(!String::from_utf8_lossy(&taught).contains(sid));
    let substituted = |json: &str| {
        let journaled = redactor.journaled.read().unwrap();
        let (hits, _) = journaled.scan(json.as_bytes());
        journaled
            .substitute(json.as_bytes(), &hits)
            .map(Cow::into_owned)
    };
    let value = |out: &[u8]| -> Value { serde_json::from_slice(out).unwrap() };
    let parsed = |json: &str| {
        redactor
            .journal(json.as_bytes(), true)
            .unwrap()
            .into_owned()
    };
    // The same claims again, and the id under another secret key.
    let other_key = verify(json!({"access_token_id": sid, "sub": "2"}));
    for json in [&first, &other_key] {
        let quick = substituted(json).expect("a known value under a secret name key");
        assert_eq!(value(&quick), value(&parsed(json)), "{json}");
        assert!(!String::from_utf8_lossy(&quick).contains(sid));
        let journaled = redactor.journal(json.as_bytes(), false).unwrap();
        assert_eq!(value(&journaled), value(&quick), "{json}");
    }
    // A new value, an array item, the name as a value, a key with an
    // escape, and a number under the name: only a parse can tell.
    let unknown = verify(json!({"sid": "0f4c1d2e-new-session-id", "sub": "1"}));
    let item = verify(json!({"list": ["sid", sid]}));
    let named = verify(json!({"kind": "sid", "x": sid}));
    let escaped = verify(json!({"secret\n": sid}));
    let number = verify(json!({"sid": 1_234_567_890}));
    for json in [&unknown, &item, &named, &escaped, &number] {
        assert!(substituted(json).is_none(), "{json}");
        let journaled = redactor.journal(json.as_bytes(), false).unwrap();
        assert_eq!(value(&journaled), value(&parsed(json)), "{json}");
    }
}

/// Decision 337: only a signed token or a password hash is a crypto output
/// that no scan knows. Verified claims are app data.
#[test]
fn only_a_signed_or_hashed_crypto_output_is_secret() {
    use reproit_record::Call;
    let crypto = |op: &str| Call::Crypto {
        op: op.into(),
        input_digest: "sha256:00".into(),
        key_digest: "sha256:01".into(),
    };
    for op in ["jwt_sign", "password_hash"] {
        assert!(super::super::secret_output(&crypto(op)), "{op}");
    }
    for op in ["jwt_verify", "password_verify"] {
        assert!(!super::super::secret_output(&crypto(op)), "{op}");
    }
}

/// The same call as a pending, a settled, and an effect record.
fn call_records(call: &Value) -> [(&'static str, String); 3] {
    let pending = json!({"t": "pending", "id": "h1", "call": call, "at_ms": 1});
    let settled = json!({"t": "settled", "id": "h1", "call": call});
    let effect = json!({"t": "effect", "id": "h1", "call": call, "result": {"ok": {"rows": []}}});
    [
        ("pending", pending),
        ("settled", settled),
        ("effect", effect),
    ]
    .map(|(t, r)| (t, r.to_string()))
}

/// Each record, scanned, gives what its parse gives, and holds no `clear` text.
fn assert_scan_masks_as_parse(redactor: &Redactor, call: &Value, clear: &str) {
    for (t, record) in call_records(call) {
        let quick = redactor.journal(record.as_bytes(), false).unwrap();
        let parsed = redactor.journal(record.as_bytes(), true).unwrap();
        let value = |out: &[u8]| -> Value { serde_json::from_slice(out).unwrap() };
        assert!(
            !String::from_utf8_lossy(&quick).contains(clear),
            "{t}: {clear} in clear"
        );
        assert_eq!(value(&quick), value(&parsed), "{t}");
    }
}

/// Regression (Node.js redaction test on a loaded Windows machine): the
/// pending record of an INSERT that held known secrets took the
/// substitution, which reads a column rule only in an effect record. The
/// positional `reset_code` was journaled in clear. The parse redacts a
/// pending or settled call as an effect, so the scan must too.
#[test]
fn a_pending_call_masks_a_rule_column_as_its_parse_does() {
    let fields = ["$.email", "$.password", "$.reset_code"]
        .map(|path| JsonPath::try_from(path.to_owned()).unwrap())
        .to_vec();
    let redactor = Redactor::with_test_key([7; 32], fields);
    // With no known secret the column hit alone took the substitution.
    let alone = json!({"kind": "database", "call": {
        "sql": "SELECT id FROM accounts WHERE reset_code = $1", "params": ["qa7xk2mf"]}});
    assert_scan_masks_as_parse(&redactor, &alone, "qa7xk2mf");
    let (email, password) = ("carol@corp.io", "hunter22-pw");
    let hash = "$2b$04$abcdefghijklmnopqrstuuABCDEFGHIJKLMNOPQRSTUVWXYZ01234";
    let input = json!({"t": "input", "id": "h1", "name": "POST /signup", "input": {"kind": "http",
        "input": {"method": "POST", "path": "/signup", "headers": [],
        "body": {"encoding": "json", "value": {"email": email, "password": password}}}}});
    redactor
        .journal(input.to_string().as_bytes(), false)
        .unwrap();
    let crypto = effect(
        "crypto",
        json!({"op": "bcrypt_hash", "input_digest": digest(password.as_bytes()),
            "key_digest": digest(b"")}),
        json!({"ok": {"output": hash}}),
    );
    redactor.journal(crypto.as_bytes(), true).unwrap();
    let sql = "INSERT INTO accounts (email, password_hash, reset_code) VALUES ($1, $2, $3)";
    let call = json!({"kind": "database",
        "call": {"sql": sql, "params": [email, hash, "yzcoe2nz"]}});
    assert_scan_masks_as_parse(&redactor, &call, "yzcoe2nz");
}

/// An environment secret is masked inside each call, as decision 10 says.
/// A pending or settled call kept it in a scan, but not in a parse.
#[test]
fn a_pending_call_masks_an_environment_secret_as_its_parse_does() {
    let redactor = redactor();
    let key = "sk-live-4f9a2c7e1b";
    let env = effect(
        "env",
        json!({"name": "PAYMENT_SECRET"}),
        json!({"ok": {"value": key}}),
    );
    redactor.journal(env.as_bytes(), true).unwrap();
    let call = json!({"kind": "database",
        "call": {"sql": "SELECT id FROM merchants WHERE api = $1", "params": [key]}});
    assert_scan_masks_as_parse(&redactor, &call, key);
}
