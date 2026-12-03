use std::borrow::Cow;

use reproit_record::config::Redact;
use reproit_record::{Body, Call, Effect, ErrorIdentity, Input, encode_capture};
use serde_json::{Value, json};

use super::{Kind, find, has_any, normal_form};
use crate::redact::{Redactor, checked_key, mask_hex};
use crate::test_support::{capture_with, http_input};

fn found(text: &str) -> Vec<(&str, Kind)> {
    find(text)
        .into_iter()
        .map(|f| (&text[f.span], f.kind))
        .collect()
}

/// A deployment key and no field rule: what the rules mask is not personal
/// data for the detector, because it is a mask.
fn keyed() -> Redactor {
    Redactor::with_key(Redact::default(), checked_key(&[9; 32]).unwrap())
}

#[test]
fn emails_phones_and_ssns_are_found_in_free_text() {
    let text = "Happy birthday Carol Probe! Call me on +1-212-555-0199, SSN 078-05-1120";
    let want = [("+1-212-555-0199", Kind::Phone), ("078-05-1120", Kind::Ssn)];
    assert_eq!(found(text), want);
    for (text, value, kind) in [
        ("mail carol@corp.io.", "carol@corp.io", Kind::Email),
        (
            "<Carol.P+gift@mail.corp.co.uk>",
            "Carol.P+gift@mail.corp.co.uk",
            Kind::Email,
        ),
        ("/users/carol@corp.io/orders", "carol@corp.io", Kind::Email),
        ("mailto:carol@corp.io", "carol@corp.io", Kind::Email),
        (
            "?email=carol%40corp.io&x=1",
            "carol%40corp.io",
            Kind::EncodedEmail,
        ),
        ("+44 20 7946 0958", "+44 20 7946 0958", Kind::Phone),
        ("+1 (212) 555-0199 ext", "+1 (212) 555-0199", Kind::Phone),
        ("tel:+12125550199", "+12125550199", Kind::Phone),
        ("(212) 555-0199", "(212) 555-0199", Kind::Phone),
        ("(212)555.0199", "(212)555.0199", Kind::Phone),
        ("212.555.0199", "212.555.0199", Kind::Phone),
        ("call 212 555 0199 now", "212 555 0199", Kind::Phone),
        ("1-212-555-0199", "1-212-555-0199", Kind::Phone),
        ("+1 212 555 0199 2 times", "+1 212 555 0199", Kind::Phone),
        ("ssn:078-05-1120.", "078-05-1120", Kind::Ssn),
    ] {
        assert_eq!(found(text), [(value, kind)], "{text}");
    }
}

#[test]
fn timestamps_ids_prices_versions_and_masks_are_not_found() {
    let redactor = keyed();
    let masks = [
        redactor.mask("carol@corp.io"),
        redactor.mask("+1 212 555 0199"),
        redactor.mask("078-05-1120"),
        redactor.mask("carol@corp.io").replace('@', "%40"),
    ];
    let texts = [
        "2026-12-02T10:15:30Z",
        "2026-12-02 10:15:30",
        "2026-12-02T10:15:30+05:30",
        "1764670530000",
        "2125550199",
        "12125550199",
        "550e8400-e29b-41d4-a716-446655440000",
        "$1,234.56",
        "12.50",
        "1.2.3",
        "10.212.555.0199",
        "123-456-7890",
        "212-555.0199",
        "ord-078-05-1120",
        "1212-555-0199",
        "x078-05-1120",
        "078-05-11201",
        "000-12-3456 666-12-3456 900-12-3456 078-00-1120 078-05-0000",
        "icon@2x.png",
        "logo@3x.JPEG",
        "pkg@1.2.3",
        "@types/node",
        "user@localhost",
        // Regression (step 13 acceptance): the app's own sender address was
        // masked in its outbound mail, so replay of a success diverged.
        "todo@example.test",
        "ops@mail.example.com",
        "Ann@Example.ORG",
        "a@b.c",
        "carol@corp.io_x",
        "postgres://app:pw@db.corp.io/x",
        "https://carol@corp.io/",
        "+05:30",
        "+1234",
        "+0123456789",
        "1e+10",
        "v+12125550199",
    ];
    for text in texts
        .iter()
        .copied()
        .chain(masks.iter().map(String::as_str))
    {
        assert_eq!(found(text), [], "{text}");
    }
}

#[test]
fn work_and_matches_are_bounded() {
    let many = "078-05-1120 ".repeat(300);
    assert_eq!(find(&many).len(), 256);
    let long = format!("{} carol@corp.io", " ".repeat(super::TEXT_BYTES));
    assert_eq!(find(&long), []);
    let local = format!("{}@corp.io", "a".repeat(65));
    assert_eq!(find(&local), [], "a local part over 64 bytes");
    assert_eq!(found(&local[1..]), [(&local[1..], Kind::Email)]);
    let domain = format!("a@{}.io", "b".repeat(251));
    assert_eq!(find(&domain), [], "a domain over 253 bytes");
    assert!(has_any(" ".repeat(super::RECORD_BYTES + 1).as_bytes()));
}

#[test]
fn has_any_finds_what_find_finds_in_json_and_url_forms() {
    for text in [
        "Happy birthday! Call me on\n+1-212-555-0199",
        "line\t078-05-1120",
        "\u{1f}212-555-0199",
        "carol@corp.io",
        "/x?email=carol%40corp.io",
        "/x?phone=%2B1+212+555+0199",
        "/x?phone=(212)+555-0199",
        "/x?phone=212%20555%200199",
        "/x?ssn=078%2D05%2d1120",
    ] {
        let json = serde_json::to_vec(&json!({"t": "end", "message": text})).unwrap();
        assert!(has_any(&json), "{text}");
    }
    let redactor = keyed();
    for text in [
        "{\"t\":\"end\",\"at\":\"2026-12-02T10:15:30+00:00\",\"n\":1764670530000}".to_owned(),
        format!("{{\"email\":\"{}\"}}", redactor.mask("carol@corp.io")),
        format!(
            "{{\"path\":\"/x?email={}\"}}",
            redactor.mask("c@d.io").replace('@', "%40")
        ),
    ] {
        assert!(!has_any(text.as_bytes()), "{text}");
    }
}

/// Each way to write one phone number or SSN gets one mask, so `reproit
/// remove --subject "+1-212-555-0199"` finds all of them.
#[test]
fn phone_numbers_and_ssns_get_one_mask_in_any_format() {
    for phone in [
        "+1 212 555 0199",
        "(212) 555-0199",
        "212.555.0199",
        "1-212-555-0199",
    ] {
        assert_eq!(
            normal_form(phone).as_deref(),
            Some("+12125550199"),
            "{phone}"
        );
    }
    assert_eq!(normal_form(" 078-05-1120 ").as_deref(), Some("078051120"));
    assert_eq!(
        normal_form("+44 20 7946 0958").as_deref(),
        Some("+442079460958")
    );
    assert_eq!(normal_form("call 212.555.0199"), None);
    assert_eq!(normal_form("carol@corp.io"), None);
    let redactor = keyed();
    let mask = redactor.mask("+1-212-555-0199");
    assert!(mask_hex(&mask).is_some() && !mask.contains('@'), "{mask}");
    assert_eq!(redactor.mask("(212) 555-0199"), mask);
    assert_eq!(redactor.mask(&mask), mask);
}

fn text_of(capture: &reproit_record::Capture) -> String {
    String::from_utf8(encode_capture(capture).unwrap()).unwrap()
}

const GIFT: &str = "Happy birthday Carol Probe! Call me on +1-212-555-0199, SSN 078-05-1120";

/// Regression (step 13 adoption trial 9): a gift message, a URL-encoded
/// email in a query, and an SSN in free text reached the capture in clear.
/// The name `Carol Probe` has no pattern, so no detector can find it: only a
/// field rule masks a name.
#[test]
fn trial_9_personal_data_in_free_text_is_masked_in_the_capture() {
    let redactor = keyed();
    let path = "/orders?email=carol%40corp.io&gift=1";
    let input = http_input("POST", path, json!({"gift_message": GIFT}));
    let sql = "INSERT INTO notes (body) VALUES ('SSN 078-05-1120')";
    let effects = vec![
        Effect::new(
            0,
            Call::Database {
                sql: sql.into(),
                params: vec![json!(GIFT)],
            },
            json!({"ok": {"rows": [{"note": "ssn 078-05-1120 on file"}]}}),
        ),
        Effect::new(
            1,
            Call::Http {
                method: "GET".into(),
                url: "https://crm.test/find?phone=%2B1+212+555+0199".into(),
                headers: vec![],
                body: Body::Empty,
            },
            json!({"ok": {"status": 200}}),
        ),
    ];
    let mut capture = capture_with(input, effects, json!({"echo": GIFT}));
    capture.target.name = format!("POST {path}");
    capture.target.outcome.error = Some(ErrorIdentity {
        error_type: "E".into(),
        frame: "a.js:1".into(),
        route: "POST /orders".into(),
        function: String::new(),
        message: "no user carol@corp.io".into(),
    });
    let redacted = redactor.redact(capture);
    let text = text_of(&redacted);
    for value in [
        "carol%40corp.io",
        "carol@corp.io",
        "212-555-0199",
        "212+555+0199",
        "078-05-1120",
    ] {
        assert!(!text.contains(value), "{value} leaked: {text}");
    }
    let email = redactor.mask("carol@corp.io");
    let (phone, ssn) = (redactor.mask("+12125550199"), redactor.mask("078-05-1120"));
    let encoded = email.replace('@', "%40");
    let Input::Http { path: masked, .. } = &redacted.target.input else {
        panic!("http input expected");
    };
    assert_eq!(masked, &format!("/orders?email={encoded}&gift=1"));
    assert_eq!(redacted.target.name, format!("POST {masked}"));
    let Call::Database { sql, .. } = &redacted.target.effects[0].call else {
        panic!("database call expected");
    };
    assert_eq!(
        sql,
        &format!("INSERT INTO notes (body) VALUES ('SSN {ssn}')")
    );
    let Call::Http { url, .. } = &redacted.target.effects[1].call else {
        panic!("http call expected");
    };
    assert_eq!(url, &format!("https://crm.test/find?phone={phone}"));
    assert!(
        text.contains(&format!("Call me on {phone}, SSN {ssn}")),
        "{text}"
    );
    // Masked identities feed the subject index.
    let mut subjects = [&email, &phone, &ssn].map(|m| mask_hex(m).unwrap().to_owned());
    subjects.sort();
    assert_eq!(redacted.subjects, subjects);
    // A redacted capture is redacted again with no change.
    let mut again = redacted.clone();
    again.wanted = true;
    let again = redactor.redact(again);
    assert_eq!(
        (again.target, again.expected),
        (redacted.target, redacted.expected)
    );
}

/// The digest of JWT claims with personal data is the same in record (real
/// values) and in replay (masks from the capture).
#[test]
fn claims_with_personal_data_digest_the_same_in_record_and_replay() {
    let redactor = keyed();
    let claims = |note: &str| format!(r#"{{"payload":{{"note":"{note}","sub":"7"}}}}"#);
    let masked = format!(
        "Call {} or {}",
        redactor.mask("212-555-0199"),
        redactor.mask("dan@corp.io")
    );
    assert_eq!(
        redactor.crypto_json_digest(&claims("Call 212-555-0199 or dan@corp.io")),
        redactor.crypto_json_digest(&claims(&masked))
    );
}

fn begin(name: &str, path: &str, body: &Value) -> String {
    json!({"t": "begin", "id": "h1", "name": name, "parent": null,
        "input": {"kind": "http", "input": {"method": "POST", "path": path,
        "headers": [], "body": {"encoding": "json", "value": body}}}})
    .to_string()
}

fn effect(kind: &str, call: Value, result: Value) -> String {
    let mut record = json!({"t": "effect", "id": "h1", "call": {"kind": kind}});
    (record["call"]["call"], record["result"]) = (call, result);
    record.to_string()
}

/// Regression (step 13 adoption trial 9): the journal held the gift
/// message, the URL-encoded email, and the SSN in clear.
#[test]
fn trial_9_personal_data_in_free_text_is_masked_in_the_journal() {
    use base64::Engine as _;
    let redactor = keyed();
    let path = "/orders?email=carol%40corp.io";
    let raw = base64::engine::general_purpose::STANDARD.encode(json!({"m": GIFT}).to_string());
    let node = json!({"t": "begin", "id": "h2", "name": "POST /n", "parent": null,
        "input": {"kind": "http", "input": {"method": "POST", "path": "/n", "headers": [],
        "body": {"raw": raw, "content_type": "application/json"}}}});
    let records = [
        begin(
            &format!("POST {path}"),
            path,
            &json!({"gift_message": GIFT}),
        ),
        node.to_string(),
        effect(
            "database",
            json!({"sql": "SELECT * FROM notes WHERE ssn = '078-05-1120'", "params": []}),
            json!({"ok": {"rows": [{"note": GIFT}]}}),
        ),
        effect(
            "cache",
            json!({"command": "GET", "args": ["u:carol%40corp.io"]}),
            json!({"ok": null}),
        ),
        json!({"t": "end", "id": "h1", "status": 500, "error": {"error_type": "E",
            "frame": "", "route": "POST /orders", "message": "SSN 078-05-1120 taken"}})
        .to_string(),
    ];
    let mut written = String::new();
    for json in records {
        let out = redactor.journal(json.as_bytes(), false).unwrap();
        assert!(matches!(out, Cow::Owned(_)), "{json}");
        // Masking a mask changes nothing, and the bytes path is the parse path.
        let again = redactor.journal(&out, false).unwrap();
        assert!(
            matches!(again, Cow::Borrowed(_)),
            "{}",
            String::from_utf8_lossy(&out)
        );
        let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        let parsed = redactor.journal(json.as_bytes(), true).unwrap();
        assert_eq!(value(&out), value(&parsed), "{json}");
        written.push_str(std::str::from_utf8(&out).unwrap());
    }
    for value in [
        "carol%40corp.io",
        "carol@corp.io",
        "212-555-0199",
        "078-05-1120",
    ] {
        assert!(!written.contains(value), "{value} leaked: {written}");
    }
    let (phone, ssn) = (redactor.mask("+12125550199"), redactor.mask("078051120"));
    assert!(
        written.contains(&format!("Call me on {phone}, SSN {ssn}")),
        "{written}"
    );
    let encoded = redactor.mask("carol@corp.io").replace('@', "%40");
    assert!(
        written.contains(&format!("POST /orders?email={encoded}\"")),
        "{written}"
    );
    assert!(written.contains(&format!("\"u:{encoded}\"")), "{written}");
    assert!(written.contains(&format!("ssn = '{ssn}'")), "{written}");
}

#[test]
fn journal_records_with_no_personal_data_stay_borrowed() {
    let redactor = keyed();
    for json in [
        effect(
            "clock",
            json!({"source": "wall"}),
            json!({"ok": 1_764_670_530_000_u64}),
        ),
        begin(
            "GET /x?at=2026-12-02T10:15:30Z",
            "/x",
            &json!({"price": "$1,234.56"}),
        ),
        effect(
            "random",
            json!({"bytes": 16}),
            json!({"ok": "212555019907805112012125550199ab"}),
        ),
    ] {
        let out = redactor.journal(json.as_bytes(), false).unwrap();
        assert!(matches!(out, Cow::Borrowed(_)), "{json}");
    }
}

/// Regression (trial 10): a Luhn-valid card number went to the sink and to a
/// kept check in clear, because no rule named its field (`$.card.pan`).
#[test]
fn trial_10_card_numbers_are_found_by_shape() {
    for (text, value) in [
        ("5555555555554444", "5555555555554444"),
        ("pay with 4111 1111 1111 1111 now", "4111 1111 1111 1111"),
        ("4111-1111-1111-1111.", "4111-1111-1111-1111"),
        ("amex 378282246310005", "378282246310005"),
        ("card:2223003122003222", "2223003122003222"),
        ("6011111111111117", "6011111111111117"),
        ("4000000000000000006", "4000000000000000006"),
        ("4222222222222", "4222222222222"),
    ] {
        assert_eq!(found(text), [(value, Kind::Card)], "{text}");
    }
    for text in [
        // Timestamps and IDs: no brand starts with 1, 7, 8, or 9.
        "1796286916351",
        "1796286916351234",
        "9999999999999995",
        // A wrong check digit, too many digits, mixed separators.
        "4111111111111112",
        "41111111111111111111",
        "4111 1111-1111 1111",
        // Inside a word or a longer digit run.
        "x5555555555554444",
        "order-5555555555554444",
        "5555555555554444a",
        // A Mastercard prefix with a Visa length.
        "5555555555555",
    ] {
        assert_eq!(found(text), [], "{text}");
    }
    for text in ["5555555555554444", "card\n4111 1111 1111 1111"] {
        let json = serde_json::to_vec(&json!({"t": "end", "message": text})).unwrap();
        assert!(has_any(&json), "{text}");
    }
    let timestamps = br#"{"t":"effect","at_us":1796286916351234,"id":"1796286916351"}"#;
    assert!(!has_any(timestamps));
    let a = normal_form("4111 1111 1111 1111");
    assert_eq!(a.as_deref(), Some("4111111111111111"));
    assert_eq!(a, normal_form("4111-1111-1111-1111"));
}

#[test]
fn trial_10_a_card_number_in_a_body_is_masked_in_the_capture() {
    let body = json!({"card": {"pan": "5555555555554444", "note": "or 4111 1111 1111 1111"}});
    let capture = capture_with(http_input("POST", "/orders", body), vec![], Value::Null);
    let text = text_of(&keyed().redact(capture));
    assert!(!text.contains("5555555555554444"), "{text}");
    assert!(!text.contains("4111 1111 1111 1111"), "{text}");
}

/// Regression (trial 11): a dotted card and a Maestro card stayed in clear.
#[test]
fn trial_11_dotted_cards_and_more_brands_are_found() {
    for text in [
        // Dotted, in each grouping that a card has.
        "4111.1111.1111.1111",
        "4000.0000.0000.0000.006",
        "3782.822463.10005",
        "3056.930902.5904",
        // Maestro, from the published prefixes and the general ranges.
        "6759649826438453",
        "6759649826430",
        "5018123456789014",
        "5020123456789010",
        "5038123456789010",
        "5893123456789014",
        "6304123456782",
        "6761123456789011",
        "6762123456789010",
        "6763123456789019",
        "5612345678901230",
        "5712345678901239",
        "5812345678901238",
        // RuPay, Mir, Verve, Discover 644 to 649, and InterPayment 636.
        "6070123456789017",
        "6522123456789011",
        "8170123456789012",
        "8270123456789011",
        "5085123456789012",
        "2200123456789019",
        "2204123456789015",
        "5060991234567895",
        "6500021234567890127",
        "6440123456789010",
        "6490123456789019",
        "6363123456789013",
    ] {
        assert_eq!(found(text), [(text, Kind::Card)], "{text}");
        let json = serde_json::to_vec(&json!({"t": "end", "message": text})).unwrap();
        assert!(has_any(&json), "{text}");
    }
    assert_eq!(
        normal_form("4111.1111.1111.1111").as_deref(),
        Some("4111111111111111")
    );
    for text in [
        // Prices, decimals, versions, and IP addresses.
        "4111.11",
        "4111111111111.11",
        "4.1.1.1",
        "4.1.1.1.1.1.1.1.1.1.1.1.1.1.1.1",
        "203.0.113.45",
        "255.255.255.255.255",
        "2026.1201.0915.30",
        // Groups that no card has, and mixed separators.
        "411.11111.1111.1111",
        "41111.111.1111.1111",
        "4111.1111-1111.1111",
        // Timestamps, and IDs that start with 1, 7, 8, or 9.
        "1796286916351234",
        "7012345678901232",
        "9012345678901238",
        "8312345678901237",
        "81701234567890121",
        // A wrong check digit, 12 digits, and prefixes that no brand has.
        "6759649826438454",
        "501812345673",
        "2205123456789014",
        "6600123456789016",
        "5912345678901237",
    ] {
        assert_eq!(found(text), [], "{text}");
        let json = serde_json::to_vec(&json!({"t": "end", "message": text})).unwrap();
        assert!(!has_any(&json), "{text}");
    }
    // A decimal in text is no card. The prefilter of raw JSON cannot tell a
    // string from a number, so it costs a parse.
    assert_eq!(found("4111111111111111.5"), []);
}

/// A word of digits before a card in one run of digits and spaces: the
/// prefilter looked only at the start of the run.
#[test]
fn a_card_after_a_word_of_digits_is_found() {
    let text = "qty 1 4111 1111 1111 1111";
    assert_eq!(found(text), [("4111 1111 1111 1111", Kind::Card)]);
    let json = serde_json::to_vec(&json!({"note": text})).unwrap();
    assert!(has_any(&json));
}

/// Regression (trial 11): `{"pan": 4111111111111111}` stayed in clear,
/// because redaction read only strings.
#[test]
fn trial_11_a_card_as_a_json_number_is_found() {
    use super::card_number;
    let card = |json: &str| {
        let number: serde_json::Number = json.parse().unwrap();
        card_number(&number)
    };
    let pan = Some("4111111111111111".to_owned());
    assert_eq!(card("4111111111111111"), pan);
    assert_eq!(card("4111111111111111.0"), pan);
    assert_eq!(card("4.111111111111111e15"), pan);
    assert_eq!(
        card("6759649826438453").as_deref(),
        Some("6759649826438453")
    );
    // Above 2^53 an f64 has lost the last digits: the brand is enough.
    assert_eq!(
        card("6.011111111111111e18").as_deref(),
        Some("6011111111111110656")
    );
    // An integer above 2^53 is exact, so it must have a valid Luhn digit.
    assert_eq!(
        card("6500021234567890127").as_deref(),
        Some("6500021234567890127")
    );
    for json in [
        "4111111111111112",
        "-4111111111111111",
        "4111111111111.5",
        "1796286916351234",
        "9.1e18",
        "6e18",
        "411111111111",
        "4111.11",
        "6500021234567890128",
    ] {
        assert_eq!(card(json), None, "{json}");
    }
    for record in [
        r#"{"pan":4111111111111111}"#,
        r#"{"pan":4111111111111111.0}"#,
        r#"{"pan":4.111111111111111e15}"#,
        r#"{"pan":4.111111111111111E+15}"#,
        "[1,6759649826438453]",
    ] {
        assert!(has_any(record.as_bytes()), "{record}");
    }
    for record in [
        r#"{"at_us":1796286916351234,"price":4111.11,"n":4.5e3}"#,
        r#"{"pan":-4111111111111111,"x":4111111111111112}"#,
        r#"{"v":"4.1.1.1","ip":"203.0.113.45","f":4111111111111.25}"#,
    ] {
        assert!(!has_any(record.as_bytes()), "{record}");
    }
}

// Cards of the brands that trial 11 found missing: RuPay, Mir, Verve,
// Discover 644 to 649, and InterPayment.
const NEW_BRANDS: [&str; 5] = [
    "8170123456789012",
    "2200123456789019",
    "5060991234567895",
    "6440123456789010",
    "6363123456789013",
];

fn trial_11_body() -> Value {
    json!({"pan": 4_111_111_111_111_111_u64, "maestro": "6759649826438453",
        "note": "or 5555.5555.5555.4444", "f": 6_011_111_111_111_117.0_f64,
        "brands": NEW_BRANDS.join(", "), "qty": 3, "id": 1_796_286_916_351_234_u64})
}

#[test]
fn trial_11_card_forms_are_masked_in_the_capture() {
    let redactor = keyed();
    let row = json!({"ok": {"rows": [{"pan": 4_111_111_111_111_111_u64, "n": 7}]}});
    let call = Call::Database {
        sql: "SELECT pan FROM cards WHERE id = $1".into(),
        params: vec![json!(5_555_555_555_554_444_u64)],
    };
    let effect = Effect::new(0, call, row);
    let capture = capture_with(
        http_input("POST", "/orders", trial_11_body()),
        vec![effect],
        Value::Null,
    );
    let redacted = redactor.redact(capture);
    let text = text_of(&redacted);
    for value in [
        "4111111111111111",
        "6759649826438453",
        "5555.5555.5555.4444",
        "5555555555554444",
        "6011111111111117",
    ]
    .iter()
    .chain(&NEW_BRANDS)
    {
        assert!(!text.contains(value), "{value} leaked: {text}");
    }
    // The number becomes the mask of its digits, the same mask as its text.
    let Input::Http {
        body: Body::Json { value },
        ..
    } = &redacted.target.input
    else {
        panic!("{text}");
    };
    assert_eq!(value["pan"], json!(redactor.mask("4111111111111111")));
    assert_eq!(
        value["note"],
        json!(format!("or {}", redactor.mask("5555555555554444")))
    );
    assert_eq!(
        (value["qty"].clone(), value["id"].clone()),
        (json!(3), json!(1_796_286_916_351_234_u64))
    );
    let effect = &redacted.target.effects[0];
    assert_eq!(effect.result["ok"]["rows"][0]["pan"], value["pan"]);
    assert_eq!(effect.result["ok"]["rows"][0]["n"], json!(7));
}

#[test]
fn trial_11_card_forms_are_masked_in_the_journal() {
    let redactor = keyed();
    let row = json!({"ok": {"rows": [{"pan": 4_111_111_111_111_111_u64}]}});
    let records = [
        begin("POST /orders", "/orders", &trial_11_body()),
        effect(
            "database",
            json!({"sql": "SELECT 1", "params": []}),
            row.clone(),
        ),
        // A number that holds the known card in its digits is no card, and
        // the record must stay valid JSON.
        effect(
            "database",
            json!({"sql": "SELECT 1", "params": [94_111_111_111_111_111_u64]}),
            row,
        ),
        r#"{"t":"end","id":"h1","status":200,"n":4.111111111111111e15}"#.to_owned(),
    ];
    let mut written = String::new();
    for json in records {
        let out = redactor.journal(json.as_bytes(), false).unwrap();
        assert!(matches!(out, Cow::Owned(_)), "{json}");
        let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        // Masking a mask changes nothing. A record that holds the digits of
        // a known card inside a longer number is parsed again, because only
        // the parse can tell a number from a string.
        let again = redactor.journal(&out, false).unwrap();
        assert_eq!(value(&again), value(&out), "{json}");
        let parsed = redactor.journal(json.as_bytes(), true).unwrap();
        assert_eq!(value(&out), value(&parsed), "{json}");
        written.push_str(std::str::from_utf8(&out).unwrap());
        written.push('\n');
    }
    for value in [
        "\"4111111111111111",
        ":4111111111111111",
        "6759649826438453",
        "5555.5555",
        "6011111111111117",
    ]
    .iter()
    .chain(&NEW_BRANDS)
    {
        assert!(!written.contains(value), "{value} leaked: {written}");
    }
    let mask = redactor.mask("4111111111111111");
    assert_eq!(written.matches(&mask).count(), 4, "{written}");
    assert!(written.contains("94111111111111111"), "{written}");
}
