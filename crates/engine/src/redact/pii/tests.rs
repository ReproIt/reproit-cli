use std::borrow::Cow;

use reproit_record::config::Redact;
use reproit_record::{Body, Call, Effect, ErrorIdentity, Input, System, encode_capture};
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

/// The prefilter decodes without offsets, and gets the same bytes.
#[test]
fn the_prefilter_decodes_as_the_scan_decodes() {
    for (text, plus_from) in [
        ("/x?phone=%2B1+212+555+0199", 0),
        ("/a+b?c=%41+%zz%4", 3),
        ("2026-12-02T10:15:30+00:00", 0),
        ("", 0),
    ] {
        let (decoded, starts) = super::url_decode(text.as_bytes(), plus_from);
        assert_eq!(
            super::url_decoded(text.as_bytes(), plus_from),
            decoded,
            "{text}"
        );
        assert_eq!(starts.len(), decoded.len() + 1, "{text}");
        assert_eq!(starts.last(), Some(&text.len()), "{text}");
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
                system: System::Postgres,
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
/// Now (decision 179) a card is any run of 13 to 19 digits that passes the
/// Luhn check, with no brand.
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
        // No brand has these prefixes. A 16-digit ID that passes the Luhn
        // check is masked: the owner chose this false positive.
        ("1234567890128", "1234567890128"),
        ("9999999999999995", "9999999999999995"),
        // A `-` or `/` before the run is not in it, and does not stop it.
        ("order-5555555555554444", "5555555555554444"),
        ("/cards/5555555555554444/x", "5555555555554444"),
        ("-4111111111111111", "4111111111111111"),
        // Regression (trial 14): an encoded `=` joined the digits to a word.
        ("card%3D4111111111111111", "4111111111111111"),
        ("card%5Bnumber%5D%3D4242424242424242", "4242424242424242"),
    ] {
        assert_eq!(found(text), [(value, Kind::Card)], "{text}");
    }
    for text in [
        // Timestamps and IDs that fail the Luhn check.
        "1796286916351",
        "1796286916351234",
        // A wrong check digit, too many digits, too few digits.
        "4111111111111112",
        "41111111111111111111",
        // A run inside a word: a hex digest, a mask, or an ID.
        "x5555555555554444",
        "5555555555554444a",
        "id_5555555555554444",
        // A Luhn-valid run of 12 digits and one of 20.
        "411111111117",
        "12345678901234567894",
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
/// The rule of decision 179 finds every card form with no brand table, and
/// decision 187 allows one kind of separator in a number.
#[test]
fn trial_11_dotted_cards_and_more_brands_are_found() {
    for text in [
        // Dotted, in each grouping that a card has.
        "4111.1111.1111.1111",
        "4000.0000.0000.0000.006",
        "3782.822463.10005",
        "3056.930902.5904",
        // Maestro, 16 and 19 digits, and other brands.
        "6759649826438453",
        "6759649826438453003",
        "6759649826430",
        "5018123456789014",
        "6304123456782",
        "8170123456789012",
        "2200123456789019",
        "6500021234567890127",
        // Regression (trial 13): `/` and a run of 2 or 3 spaces, in the
        // groups of a card.
        "4111/1111/1111/1111",
        "3782/822463/10005",
        "4111  1111  1111  1111",
        "4111   1111   1111   1111",
        "3782  822463  10005",
        // Regression (trial 14): a tab, also as a JSON escape in JSON text,
        // and a URL-encoded space.
        "4111\t1111\t1111\t1111",
        "3782\t822463\t10005",
        "4111\\t1111\\t1111\\t1111",
        "4000+0566+5566+5556",
        "6011%200009%209013%209424",
        // With one space or `-`, the groups are free.
        "411 1111 1111 11111",
        "41-11111111-111111",
        // No brand: the Luhn check is the whole rule.
        "7012345678901232",
        "9012345678901238",
        "8312345678901237",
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
        "4111/1111/1111/1111",
        "4111  1111  1111  1111",
        "4111\t1111\t1111\t1111",
        "4111+1111+1111+1111",
        "4111%201111%201111%201111",
    ] {
        assert_eq!(normal_form(text).as_deref(), Some("4111111111111111"));
    }
    for text in [
        // Prices, decimals, versions, IP addresses, and dates: fewer than 13
        // digits.
        "4111.11",
        "4.1.1.1",
        "203.0.113.45",
        "255.255.255.255",
        "2026-12-02T10:15:30Z",
        // 13 to 19 digits that fail the Luhn check.
        "4111111111111.11",
        "2026.1201.0915.30",
        "6759649826438454",
        "6759649826438453000",
        "1796286916351234",
        // 12 and 20 digits that pass it.
        "411111111117",
        "5018.1234.5673",
        "12345678901234567894",
        "1234 5678 9012 3456 7894",
        // Decision 187: a date, a version, and numbers that mix separators.
        "2024/01/15",
        "1.2.3.4",
        "4111 1111-1111.1111",
        "4111 1111  1111 1111",
        "4111/1111-1111/1111",
        // `.`, `/`, or 2 or 3 spaces with groups that no card has. Each one
        // passes the Luhn check.
        "4.1.1.1.1.1.1.1.1.1.1.1.1.1.1.1",
        "41.11111111.111111",
        "41/11/1111/1111/1111",
        "41111  11111  111111",
        // 4 spaces are not one separator: these are four short runs.
        "4111    1111    1111    1111",
        // A tab needs the groups of a card, so columns of numbers stay.
        "411\t11111\t11111\t111",
        "4111\t1111 1111 1111",
    ] {
        assert_eq!(found(text), [], "{text}");
        let json = serde_json::to_vec(&json!({"t": "end", "message": text})).unwrap();
        assert!(!has_any(&json), "{text}");
    }
    // A decimal in text has groups that no card has, but its whole part is
    // a sub-run that is a card (decision 187).
    assert_eq!(
        found("4111111111111111.3"),
        [("4111111111111111", Kind::Card)]
    );
}

/// Regression (decision 187): a run that failed the card rule was rejected
/// whole, so a card next to an expiry date or a path segment stayed in
/// clear. Each sub-run of one separator kind that meets the rules is a
/// card, and the other bytes stay.
#[test]
fn a_card_inside_a_longer_run_is_found() {
    for (text, cards) in [
        ("4111 1111 1111 1111 12/25", &["4111 1111 1111 1111"][..]),
        ("/cards/4111111111111111/2", &["4111111111111111"]),
        ("qty 1 4111 1111 1111 1111", &["4111 1111 1111 1111"]),
        ("4111111111111111.3", &["4111111111111111"]),
        (
            "2024/01/15 1.2.3.4 4111 1111 1111 1111 12/25",
            &["4111 1111 1111 1111"],
        ),
        // `4 5555 5555 5555` passes the Luhn check too. The groups of a card
        // come first, so the `4` of the version stays with it.
        ("1.2.3.4 5555 5555 5555 4444", &["5555 5555 5555 4444"]),
        (
            "4111 1111 1111 1111 5555 5555 5555 4444",
            &["4111 1111 1111 1111", "5555 5555 5555 4444"],
        ),
        ("4111.1111.1111.1111-12-25", &["4111.1111.1111.1111"]),
    ] {
        let want: Vec<_> = cards.iter().map(|card| (*card, Kind::Card)).collect();
        assert_eq!(found(text), want, "{text}");
        let json = serde_json::to_vec(&json!({"note": text})).unwrap();
        assert!(has_any(&json), "{text}");
    }
    for text in [
        // Dates and versions in a long run: each one passes the Luhn check,
        // but its groups have no card shape.
        "2024/01/15/2025/02/13",
        "1.2.3.4.5.6.7.8.9.1.2.3.3",
        "2024/01/15-2025/02/16",
        "2024/01/15 1.2.3.4 12/25",
        // A word of digits with no separator is one group: no sub-run.
        "12345678901234567894",
    ] {
        assert_eq!(found(text), [], "{text}");
        let json = serde_json::to_vec(&json!({"note": text})).unwrap();
        assert!(!has_any(&json), "{text}");
    }
    // A letter before the run stops the sub-run that starts there. Raw JSON
    // does not read that byte, so the prefilter costs a parse.
    assert_eq!(found("x4111 1111 1111 1111 12"), []);
}

/// The trial forms of decision 187 in a capture and in the journal: the
/// card is masked, and the expiry date and the path stay.
fn sub_run_body() -> Value {
    json!({"expiry": "4111 1111 1111 1111 12/25", "path": "/cards/4111111111111111/2",
        "long": "2024/01/15 1.2.3.4 4111 1111 1111 1111", "date": "2024/01/15/2025/02/13",
        "version": "1.2.3.4.5.6.7.8.9.1.2.3.3"})
}

fn assert_sub_runs_masked(redactor: &Redactor, value: &Value) {
    let mask = redactor.mask("4111111111111111");
    assert_eq!(value["expiry"], json!(format!("{mask} 12/25")));
    assert_eq!(value["path"], json!(format!("/cards/{mask}/2")));
    assert_eq!(value["long"], json!(format!("2024/01/15 1.2.3.4 {mask}")));
    assert_eq!(value["date"], json!("2024/01/15/2025/02/13"));
    assert_eq!(value["version"], json!("1.2.3.4.5.6.7.8.9.1.2.3.3"));
}

#[test]
fn a_card_inside_a_longer_run_is_masked_in_the_capture() {
    let redactor = keyed();
    let input = http_input("POST", "/orders", sub_run_body());
    let redacted = redactor.redact(capture_with(input, vec![], Value::Null));
    let Input::Http {
        body: Body::Json { value },
        ..
    } = &redacted.target.input
    else {
        panic!("http input expected");
    };
    assert_sub_runs_masked(&redactor, value);
}

#[test]
fn a_card_inside_a_longer_run_is_masked_in_the_journal() {
    let redactor = keyed();
    let record = begin("POST /orders", "/orders", &sub_run_body());
    let out = redactor.journal(record.as_bytes(), false).unwrap();
    let parsed = redactor.journal(record.as_bytes(), true).unwrap();
    let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
    assert_eq!(value(&out), value(&parsed));
    let out = value(&out);
    assert_sub_runs_masked(&redactor, &out["input"]["input"]["body"]["value"]);
}

/// A JSON escape before a card in raw JSON: its hex digits can join the run
/// of digits. The prefilter finds what the parse finds.
#[test]
fn the_prefilter_finds_a_card_after_a_json_escape() {
    for text in [
        "\u{19}4111111111111111",
        "\u{1f}4111111111111111",
        "\u{19} 4111 1111 1111 1111",
        "\t4111111111111111",
    ] {
        assert_eq!(found(text).len(), 1, "{text:?}");
        let json = serde_json::to_vec(&json!({"note": text})).unwrap();
        assert!(has_any(&json), "{text:?}");
    }
}

/// The prefilter reads every fourth byte. Each card form at each offset,
/// and random runs of digits and separators, must still be found.
#[test]
fn the_prefilter_finds_each_card_at_each_offset() {
    let numbers = [
        "4111111111111111",
        "4.111111111111111e15",
        "4.111111111111111E+15",
        "41111111111111110e-1",
        "4111111111111111.0",
    ];
    let texts = [
        "4111111111111111",
        "4111 1111 1111 1111",
        "41-11-11-11-11-11-11-11",
        "4111.1111.1111.1111",
        "4111/1111/1111/1111",
        "4111  1111  1111  1111",
        "4111   1111   1111   1111",
        "3782   822463   10005",
        "4111\t1111\t1111\t1111",
        "3782\t822463\t10005",
        "4111\\t1111\\t1111\\t1111",
        "4000+0566+5566+5556",
        "6011%200009%209013%209424",
        "card%3D4111111111111111",
    ];
    for pad in 0..8 {
        let key = "k".repeat(pad + 1);
        for number in numbers {
            let record = format!("{{\"{key}\":{number}}}");
            assert!(has_any(record.as_bytes()), "{record}");
        }
        for text in texts {
            let note = format!("{}{text}", " ".repeat(pad));
            let json = serde_json::to_vec(&json!({ key.as_str(): note })).unwrap();
            assert!(has_any(&json), "{note}");
        }
    }
    // A small linear congruential generator: the cases are the same in
    // each run.
    let mut state = 0x2545_f491_u64;
    let mut next = |bound: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(state >> 33).unwrap() % bound
    };
    // Mostly digits, so that many texts hold a card.
    let alphabet = b"01234567890123456789012345678901234567890123456789  ./-x\n";
    let mut cards = 0;
    for _ in 0..20_000 {
        let len = 10 + next(30);
        let text: String = (0..len)
            .map(|_| char::from(alphabet[next(alphabet.len())]))
            .collect();
        if find(&text).iter().any(|f| f.kind == Kind::Card) {
            cards += 1;
            let json = serde_json::to_vec(&json!({ "n": text })).unwrap();
            assert!(has_any(&json), "{text:?}");
        }
    }
    assert!(cards > 200, "{cards} texts with a card");
    // Cards inside longer runs: digit groups and separators of any kind
    // before and after a card form.
    let forms = [
        "4111 1111 1111 1111",
        "4111-1111-1111-1111",
        "4111.1111.1111.1111",
        "4111/1111/1111/1111",
        "4111  1111  1111  1111",
        "4111111111111111",
        "3782/822463/10005",
    ];
    let separators = [" ", "-", ".", "/", "  ", "   "];
    let mut inside = 0;
    for _ in 0..20_000 {
        let (before, after) = (next(4), next(4));
        let mut parts = Vec::new();
        for index in 0..before + 1 + after {
            if index == before {
                parts.push(forms[next(forms.len())].to_owned());
            } else {
                let width = 1 + next(5);
                parts.push(
                    (0..width)
                        .map(|_| char::from(b"0123456789"[next(10)]))
                        .collect(),
                );
            }
        }
        let mut text = parts[0].clone();
        for part in &parts[1..] {
            text.push_str(separators[next(separators.len())]);
            text.push_str(part);
        }
        if find(&text).iter().any(|f| f.kind == Kind::Card) {
            inside += 1;
            let json = serde_json::to_vec(&json!({ "n": text })).unwrap();
            assert!(has_any(&json), "{text:?}");
        }
    }
    assert!(inside > 10_000, "{inside} texts with a card inside");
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
    assert_eq!(card("41111111111111110e-1"), pan);
    assert_eq!(
        card("6759649826438453").as_deref(),
        Some("6759649826438453")
    );
    // An integer of 19 digits is exact.
    assert_eq!(
        card("6759649826438453003").as_deref(),
        Some("6759649826438453003")
    );
    // No brand: a 16-digit ID that passes the Luhn check is a card.
    assert_eq!(
        card("9999999999999995").as_deref(),
        Some("9999999999999995")
    );
    for json in [
        "4111111111111112",
        "-4111111111111111",
        "4111111111111.5",
        "1796286916351234",
        // Above 2^53 an f64 holds other digits (6011111111111110656), and
        // they fail the Luhn check.
        "6.011111111111111e18",
        "9.1e18",
        "6e18",
        "411111111117",
        "12345678901234567894",
        "4111.11",
        "6759649826438453000",
    ] {
        assert_eq!(card(json), None, "{json}");
    }
    for record in [
        r#"{"pan":4111111111111111}"#,
        r#"{"pan":4111111111111111.0}"#,
        r#"{"pan":4.111111111111111e15}"#,
        r#"{"pan":4.111111111111111E+15}"#,
        r#"{"pan":41111111111111110e-1}"#,
        r#"{"pan": 4.111111111111111e15}"#,
        "[1,6759649826438453]",
        "[6759649826438453003]",
    ] {
        assert!(has_any(record.as_bytes()), "{record}");
    }
    for record in [
        r#"{"at_us":1796286916351234,"price":4111.11,"n":4.5e3}"#,
        r#"{"x":4111111111111112,"y":411111111117,"z":12345678901234567894}"#,
        r#"{"v":"4.1.1.1","ip":"203.0.113.45","f":4111111111111.25}"#,
    ] {
        assert!(!has_any(record.as_bytes()), "{record}");
    }
}

/// The trial 11 forms, a 19-digit Maestro card, mixed separators, and
/// numbers that must stay raw: a run that fails the Luhn check, a run of
/// 12 digits, a run of 20 digits, and a number that mixes separators, each
/// one Luhn-valid but for the first. Also the trial 13 forms, with `/` and
/// with 2 spaces, and a date and a version.
fn luhn_rule_body() -> Value {
    json!({"pan": 4_111_111_111_111_111_u64, "dotted": "4111.1111.1111.1111",
        "maestro": "6759649826438453", "maestro_19": "6759649826438453003",
        "slashed": "5555/5555/5555/4444", "spaced": "4012  8888  8888  1881",
        "mixed": "5105 1051-0510.5100", "wrong": "card 6759649826438454",
        "short": "411111111117", "long": "12345678901234567894",
        "date": "2024/01/15", "version": "1.2.3.4",
        "id": 1_796_286_916_351_234_u64, "plus": "pay=4000+0566+5566+5556&x=1",
        "pct": "6011%200009%209013%209424", "eq": "card%3D4012888888881881",
        "tab": "3782\t822463\t10005", "columns": "411\t11111\t11111\t111"})
}

/// Values that redaction must mask, and values that must stay raw.
const LUHN_MASKED: [&str; 10] = [
    "4111111111111111",
    "4111.1111.1111.1111",
    "6759649826438453",
    "5555/5555/5555/4444",
    "4012  8888  8888  1881",
    "6759649826438453003",
    "4000+0566+5566+5556",
    "6011%200009%209013%209424",
    "4012888888881881",
    r"3782\t822463\t10005",
];
const LUHN_RAW: [&str; 8] = [
    "6759649826438454",
    "411111111117",
    "12345678901234567894",
    "5105 1051-0510.5100",
    "2024/01/15",
    "1.2.3.4",
    "1796286916351234",
    r"411\t11111\t11111\t111",
];

#[test]
fn the_luhn_rule_masks_cards_in_the_capture() {
    let redactor = keyed();
    let capture = capture_with(
        http_input("POST", "/orders", luhn_rule_body()),
        vec![],
        Value::Null,
    );
    let redacted = redactor.redact(capture);
    let text = text_of(&redacted);
    for value in LUHN_MASKED {
        assert!(!text.contains(value), "{value} leaked: {text}");
    }
    for value in LUHN_RAW {
        assert!(text.contains(value), "{value} masked: {text}");
    }
    let Input::Http {
        body: Body::Json { value },
        ..
    } = &redacted.target.input
    else {
        panic!("{text}");
    };
    let pan = redactor.mask("4111111111111111");
    assert_eq!(
        (&value["pan"], &value["dotted"]),
        (&json!(pan), &json!(pan))
    );
    assert_eq!(
        value["maestro_19"],
        json!(redactor.mask("6759649826438453003"))
    );
    assert_eq!(value["id"], json!(1_796_286_916_351_234_u64));
}

#[test]
fn the_luhn_rule_masks_cards_in_the_journal() {
    let redactor = keyed();
    let records = [
        begin("POST /orders", "/orders", &luhn_rule_body()),
        // The recorder's time is never read: a mask there breaks the record.
        r#"{"t":"end","id":"h1","status":200,"at_us":9999999999999995}"#.to_owned(),
    ];
    let mut written = String::new();
    for json in &records {
        let out = redactor.journal(json.as_bytes(), false).unwrap();
        let parsed = redactor.journal(json.as_bytes(), true).unwrap();
        let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        assert_eq!(value(&out), value(&parsed), "{json}");
        written.push_str(std::str::from_utf8(&out).unwrap());
        written.push('\n');
    }
    for value in LUHN_MASKED {
        assert!(!written.contains(value), "{value} leaked: {written}");
    }
    for value in LUHN_RAW {
        assert!(written.contains(value), "{value} masked: {written}");
    }
    assert!(written.contains(r#""at_us":9999999999999995"#), "{written}");
    let end = redactor.journal(records[1].as_bytes(), true).unwrap();
    assert!(serde_json::from_slice::<crate::journal::Record>(&end).is_ok());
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
        system: System::Postgres,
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
