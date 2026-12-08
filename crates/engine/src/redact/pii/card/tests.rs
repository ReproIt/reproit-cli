use std::borrow::Cow;

use reproit_record::{Body, Call, Effect, Input, System};
use serde_json::{Value, json};

use crate::redact::pii::tests::{begin, effect, found, keyed, text_of};
use crate::redact::pii::{Kind, find, has_any, normal_form};
use crate::redact::{Redactor, is_masked};
use crate::test_support::{capture_with, http_input};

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
    // A decimal in text is a number, not a card, also when its whole part
    // passes the card rule (decision 219, which replaces decision 187 here).
    assert_eq!(found("4111111111111111.3"), []);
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
/// card is masked, and the expiry date and the path stay. The key is not
/// `expiry`: next to a card, a value under that name is masked whole
/// (decision 197).
fn sub_run_body() -> Value {
    json!({"printed": "4111 1111 1111 1111 12/25", "path": "/cards/4111111111111111/2",
        "long": "2024/01/15 1.2.3.4 4111 1111 1111 1111", "date": "2024/01/15/2025/02/13",
        "version": "1.2.3.4.5.6.7.8.9.1.2.3.3"})
}

/// A capture also gets default masks (`defaults`), and the journal does not.
fn assert_sub_runs_masked(redactor: &Redactor, value: &Value, defaults: bool) {
    let mask = redactor.mask("4111111111111111");
    let shown = |text: String| {
        let defaulted = defaults.then(|| crate::test_support::defaulted(redactor, &text));
        json!(defaulted.unwrap_or(text))
    };
    assert_eq!(value["printed"], shown(format!("{mask} 12/25")));
    assert_eq!(value["path"], shown(format!("/cards/{mask}/2")));
    assert_eq!(value["long"], shown(format!("2024/01/15 1.2.3.4 {mask}")));
    assert_eq!(value["date"], shown("2024/01/15/2025/02/13".into()));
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
    assert_sub_runs_masked(&redactor, value, true);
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
    assert_sub_runs_masked(&redactor, &out["input"]["input"]["body"]["value"], false);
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
    let Input::Http {
        body: Body::Json { value },
        ..
    } = &redacted.target.input
    else {
        panic!("{text}");
    };
    // The Luhn rule leaves these, so they get only default masks (decision 244).
    for key in [
        "wrong", "short", "long", "mixed", "date", "version", "columns",
    ] {
        let raw = luhn_rule_body()[key].as_str().unwrap().to_owned();
        let defaulted = crate::test_support::defaulted(&redactor, &raw);
        assert_eq!(value[key], json!(defaulted), "{key}");
    }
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
    let note = format!("or {}", redactor.mask("5555555555554444"));
    assert_eq!(value["note"], json!(redactor.mask(&note)));
    assert_eq!(
        (value["qty"].clone(), value["id"].clone()),
        (json!(3), json!(1_796_286_916_351_234_u64))
    );
    let effect = &redacted.target.effects[0];
    assert_eq!(effect.result()["ok"]["rows"][0]["pan"], value["pan"]);
    assert_eq!(effect.result()["ok"]["rows"][0]["n"], json!(7));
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

/// Regression (decision 220): a `,` is no decimal mark, so a card in a CSV
/// row with one other number is a card. Decision 219 kept these raw.
#[test]
fn csv_card_rows_are_cards() {
    for (text, card) in [
        ("4111111111111111,123", "4111111111111111"),
        ("7,4111111111111111", "4111111111111111"),
        ("4111111111111111,5", "4111111111111111"),
        ("0,24285714285714285", "24285714285714285"),
        ("id,pan\n7,4111111111111111,123\n", "4111111111111111"),
    ] {
        assert_eq!(found(text), [(card, Kind::Card)], "{text}");
        let json = serde_json::to_vec(&json!({"note": text})).unwrap();
        assert!(has_any(&json), "{text}");
    }
}

/// Regression (decision 219): the card rule changed numbers that are no
/// card. A group of a decimal number passed it as a sub-run, so the ratio
/// `0.24285714285714285` became `0.` and a mask, and a migration with it
/// replayed as a changed database call (decision 215). Now a group of a
/// decimal number or an exponent is no card, and space and dash cards stay.
#[test]
fn decimal_numbers_are_no_cards() {
    for text in [
        "0.24285714285714285",
        "4111111111111111.5",
        "-0.24285714285714285",
        "price 0.24285714285714285 USD",
        "1.5e17",
        "4.111111111111111e15",
        "1.5e-4111111111111111",
        "2E+6759649826438453",
        "4111111111111111e5",
        "4111 1111 1111 1111.5",
    ] {
        assert_eq!(found(text), [], "{text}");
    }
    for (text, card) in [
        ("4111 1111 1111 1111", "4111 1111 1111 1111"),
        ("4111-1111-1111-1111", "4111-1111-1111-1111"),
        ("\"4111111111111111\"", "4111111111111111"),
        ("pan 4111111111111111.", "4111111111111111"),
        ("4111111111111111, exp 12/25", "4111111111111111"),
        // More than one `.` is no decimal number: a dotted card.
        ("4111.1111.1111.1111", "4111.1111.1111.1111"),
        ("1,4111111111111111,12/25", "4111111111111111"),
        ("1.2.4111111111111111", "4111111111111111"),
    ] {
        assert_eq!(found(text), [(card, Kind::Card)], "{text}");
        let json = serde_json::to_vec(&json!({"note": text})).unwrap();
        assert!(has_any(&json), "{text}");
    }
}

const DECIMAL_SQL: &str =
    "INSERT INTO prices (ratio, big) VALUES (0.24285714285714285, 4111111111111111.5)";
const CARD_SQL: &str = "SELECT id FROM cards WHERE pan IN \
    ('4111 1111 1111 1111', '4111-1111-1111-1111', \"4111111111111111\") \
    UNION SELECT '4111111111111111,123'";
/// The space, dash, quoted, and CSV forms (decisions 219, 220).
const CARD_FORMS: [&str; 4] = [
    "4111 1111 1111 1111",
    "4111-1111-1111-1111",
    "\"4111111111111111\"",
    "4111111111111111,123",
];

/// A capture with `values` in a JSON body, SQL text, query results, and a
/// text body. A card and a decimal that holds its digits are in separate
/// captures: the scrub masks a found card in all its places.
fn capture_of(values: &Value, sql: &str, text: String) -> reproit_record::Capture {
    let call = Call::Database {
        system: System::Postgres,
        sql: sql.into(),
        params: vec![],
    };
    let rows = json!({"ok": {"rows": [values]}});
    let input = http_input("POST", "/prices", values.clone());
    let mut capture = capture_with(input, vec![Effect::new(0, call, rows)], Value::Null);
    let outcome = reproit_record::Outcome::new(200, vec![], Body::Text { text }, None);
    (capture.target.outcome, capture.expected) = (outcome.clone(), outcome);
    capture
}

#[test]
fn decimal_numbers_stay_raw_in_a_capture_and_in_the_journal() {
    let values = json!({"ratio": 0.242_857_142_857_142_85_f64, "big": 4_111_111_111_111_111.5_f64,
        "ratio_text": "0.24285714285714285", "big_text": "4111111111111111.5",
        "exp": "1.5e17"});
    let text = format!("ratio 0.24285714285714285 big 4111111111111111.5\n{values}");
    let capture = capture_of(&values, DECIMAL_SQL, text);
    let redactor = keyed();
    let redacted = redactor.redact(capture.clone());
    // The decimal texts stay raw by default. The text body is masked whole
    // by default (decision 244), with no card mask in it.
    let target = (&redacted.target.input, &redacted.target.effects);
    assert_eq!(target, (&capture.target.input, &capture.target.effects));
    let Body::Text { text: raw } = &capture.expected.body else {
        panic!("a text body");
    };
    let masked = Body::Text {
        text: redactor.mask(raw),
    };
    assert_eq!(redacted.expected.body, masked);
    let records = [
        begin("POST /prices", "/prices", &values),
        effect(
            "database",
            json!({"sql": DECIMAL_SQL, "params": []}),
            json!({"ok": {"rows": [values]}}),
        ),
    ];
    for json in records {
        let out = keyed().journal(json.as_bytes(), true).unwrap();
        let value = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).unwrap();
        assert_eq!(value(&out), value(json.as_bytes()), "{json}");
    }
}

#[test]
fn space_dash_and_quoted_cards_are_masked_in_a_capture_and_in_the_journal() {
    let values = json!({"spaced": CARD_FORMS[0], "dashed": CARD_FORMS[1],
        "quoted": CARD_FORMS[2], "csv": CARD_FORMS[3], "pan": 4_111_111_111_111_111_u64});
    let text = format!(
        "cards {}\nid,pan\n7,{}\n{values}",
        CARD_FORMS.join(" "),
        CARD_FORMS[3]
    );
    let redactor = keyed();
    let redacted = redactor.redact(capture_of(&values, CARD_SQL, text));
    let mask = redactor.mask("4111111111111111");
    let (call, result) = (
        &redacted.target.effects[0].call,
        redacted.target.effects[0].result(),
    );
    let Call::Database { sql, .. } = call else {
        panic!("{call:?}");
    };
    let Body::Text { text } = &redacted.expected.body else {
        panic!("{:?}", redacted.expected.body);
    };
    let Input::Http {
        body: Body::Json { value },
        ..
    } = &redacted.target.input
    else {
        panic!("{:?}", redacted.target.input);
    };
    let places = [
        sql.clone(),
        text.clone(),
        value.to_string(),
        result.to_string(),
    ];
    for place in &places {
        assert!(!place.contains("4111"), "{place}");
        // A text body is masked whole by default (decision 244).
        assert!(place.contains(&mask) || is_masked(place), "{place}");
    }
    assert_eq!(value["pan"], json!(mask));
    let records = [
        begin("POST /cards", "/cards", &values),
        effect(
            "database",
            json!({"sql": CARD_SQL, "params": []}),
            json!({"ok": {"rows": [values]}}),
        ),
    ];
    for json in records {
        let out = redactor.journal(json.as_bytes(), false).unwrap();
        let out = std::str::from_utf8(&out).unwrap();
        assert!(!out.contains("4111") && out.contains(&mask), "{out}");
    }
}

/// A time in milliseconds that passes the Luhn check, as 1 in 10 do.
const LUHN_MS: u64 = 1_796_652_430_127;

/// A row with each typed value of the SDKs that holds no card (decision
/// 249), with digits that pass the Luhn check where the type allows them:
/// the pg and mysql2 hooks (`$date_ms`, `$date`, `$bytes`), MongoDB Extended
/// JSON, and the text forms of the Rust SDK (ISO time, `\x` hex bytes).
fn typed_row() -> Value {
    json!({"at": {"$date_ms": LUHN_MS}, "param_at": {"$date": "2026-12-07T14:07:10.127Z"},
        "data": {"$bytes": "AAE+4111111111111111="},
        "far": {"$date": {"$numberLong": "253402300800002"}},
        "op": {"$timestamp": {"t": 1_796_652_430, "i": 1}},
        "_id": {"$oid": "650000000000000000000017"},
        "blob": {"$binary": {"base64": "AAE+4111111111111111=", "subType": "00"}},
        "uid": {"$uuid": "00000000-0000-4000-8000-004111111111"},
        "rust_at": "2026-12-07T14:07:10.127+00:00", "rust_bytes": "\\x4111111111111111"})
}

/// The same digits outside a typed value, which stay cards.
fn plain_cards() -> Value {
    json!({"ms": LUHN_MS, "ms_text": LUHN_MS.to_string(),
        "long": {"$numberLong": "4111111111111111"}, "big": {"$bigint": "5555555555554444"}})
}

#[test]
fn a_typed_date_bytes_or_id_is_no_card_and_a_plain_number_is_one() {
    let (typed, plain) = (typed_row(), plain_cards());
    let mut row = typed.as_object().unwrap().clone();
    row.extend(plain.as_object().unwrap().clone());
    let rows = json!({"ok": {"rows": [row]}});
    let call = Call::Database {
        system: System::Postgres,
        sql: "SELECT * FROM events".into(),
        params: vec![],
    };
    let input = http_input("POST", "/events", plain.clone());
    let capture = capture_with(input, vec![Effect::new(0, call, rows.clone())], Value::Null);
    let redactor = keyed();
    let redacted = redactor.redact(capture);
    let out = &redacted.target.effects[0].result()["ok"]["rows"][0];
    for (key, value) in typed.as_object().unwrap() {
        assert_eq!(&out[key], value, "{key} stays raw and decodable");
    }
    let card = |digits: &str| json!(redactor.mask(digits));
    assert_eq!(
        out["ms"],
        card(&LUHN_MS.to_string()),
        "a plain number is a card"
    );
    assert_eq!(
        out["ms_text"],
        card(&LUHN_MS.to_string()),
        "a plain string is a card"
    );
    assert_eq!(
        out["long"],
        json!({"$numberLong": redactor.mask("4111111111111111")})
    );
    assert_eq!(
        out["big"],
        json!({"$bigint": redactor.mask("5555555555554444")})
    );
    let Input::Http {
        body: Body::Json { value },
        ..
    } = &redacted.target.input
    else {
        panic!("{:?}", redacted.target.input);
    };
    assert_eq!(value["ms"], card(&LUHN_MS.to_string()));
    // The journal parses the record, as a known digit secret forces.
    let record = effect(
        "database",
        json!({"sql": "SELECT * FROM events", "params": []}),
        rows,
    );
    for parse in [false, true] {
        let out = redactor.journal(record.as_bytes(), parse).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        let row = &out["result"]["ok"]["rows"][0];
        for (key, value) in typed.as_object().unwrap() {
            assert_eq!(&row[key], value, "{key} stays raw in the journal");
        }
        assert_eq!(row["ms"], card(&LUHN_MS.to_string()), "{out}");
    }
    // The CLI output guard and the crypto digest read values the same way.
    let mut both = json!([typed, LUHN_MS]);
    redactor.mask_pii(&mut both);
    assert_eq!(both, json!([typed, redactor.mask(&LUHN_MS.to_string())]));
}

#[test]
fn only_a_typed_value_with_one_key_holds_no_card() {
    use crate::redact::pii::holds_no_card;
    assert!(holds_no_card(&json!({"$date_ms": LUHN_MS})));
    assert!(holds_no_card(
        &json!({"$date": {"$numberLong": "253402300800002"}})
    ));
    for value in [
        json!({"$date_ms": LUHN_MS, "pan": LUHN_MS}),
        json!({"$numberLong": "4111111111111111"}),
        json!({"$bigint": "4111111111111111"}),
        json!({"date_ms": LUHN_MS}),
        json!(LUHN_MS),
        json!([{"$date_ms": LUHN_MS}]),
    ] {
        assert!(!holds_no_card(&value), "{value}");
    }
}
