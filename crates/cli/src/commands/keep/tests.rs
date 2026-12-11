use reproit_record::config::Config;
use reproit_record::{Body, PortChange, Ported};

use super::*;

/// Decision 281: `--expect` takes one status, at and inside its bounds.
#[test]
fn expect_takes_one_status_and_not_with_expect_failure() {
    for status in [100, 200, 599] {
        assert_eq!(
            stated(Some(status), false).unwrap(),
            Expect::Status { status }
        );
    }
    assert_eq!(stated(None, true).unwrap(), Expect::Kept);
    assert_eq!(stated(None, false).unwrap(), Expect::Recorded);
    for (status, failure) in [(Some(99), false), (Some(600), false), (Some(200), true)] {
        assert!(stated(status, failure).is_err(), "{status:?}");
    }
}

fn scan(value: &Value) -> Vec<String> {
    scan_with(value, &BTreeSet::new())
}

#[test]
fn the_success_corpus_keeps_one_capture_per_signature() {
    let load = |json: &str| -> Capture { reproit_record::decode_capture(json.as_bytes()).unwrap() };
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/todo-axum/reproit/kept");
    let mut kept: Vec<(PathBuf, Capture)> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .map(|path| (path.clone(), load(&std::fs::read_to_string(path).unwrap())))
        .collect();
    kept.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    let success = kept
        .iter()
        .find(|(_, c)| c.label == Label::Success)
        .unwrap()
        .1
        .clone();
    // The same capture kept again is not a twin of itself.
    assert!(corpus_twin(&kept, &success).is_none());
    // Another success with the same signature is.
    let mut copy = success.clone();
    copy.id = reproit_record::CaptureId::try_from("s-1-copy".to_owned()).unwrap();
    let twin = corpus_twin(&kept, &copy).unwrap();
    assert_eq!(twin.id, success.id);
    let (id, route) = (&success.id, &success.target.name);
    let status = success.target.outcome.status;
    assert_eq!(
        covered(twin),
        format!(
            "not kept: kept check {id} already covers {route} with status {status} and the \
             same kinds of calls. Run reproit check {id}"
        )
    );
    // A different status is a different signature, and failures are never twins.
    copy.target.outcome.status = 299;
    assert!(corpus_twin(&kept, &copy).is_none());
    let failure = kept
        .iter()
        .find(|(_, c)| c.label == Label::Failure)
        .unwrap()
        .1
        .clone();
    let mut failure_copy = failure.clone();
    failure_copy.id = reproit_record::CaptureId::try_from("f-1-copy".to_owned()).unwrap();
    assert!(corpus_twin(&kept, &failure_copy).is_none());
}

#[test]
fn the_kept_check_limit_holds_at_its_boundary() {
    assert_eq!(KEPT_CHECKS, 10_000);
    assert!(room_for_another(KEPT_CHECKS - 1));
    assert!(!room_for_another(KEPT_CHECKS));
    assert!(!room_for_another(KEPT_CHECKS + 1));
}

/// Regression: keep of a `fixed` failure or a `changed` success stored
/// the raw replayed outcome, and a time that passes the Luhn check made
/// keep refuse it as a card number. Without the key that made the
/// capture's masks, the new mask is from this process only, so the
/// capture stops naming the key.
#[test]
fn a_new_expected_outcome_is_masked_before_the_scan() {
    const STAMP: u64 = 1_796_315_793_713;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/todo-axum/reproit/kept");
    // A success capture (`s-`), chosen by name: the order of `read_dir`
    // differs by file system, and NTFS gives a failure capture first.
    let names = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name());
    let name = names
        .filter(|name| name.to_string_lossy().starts_with("s-"))
        .min();
    let text = std::fs::read_to_string(dir.join(name.unwrap())).unwrap();
    let mut capture = reproit_record::decode_capture(text.as_bytes()).unwrap();
    assert_eq!(capture.label, Label::Success);
    let other_key = Some("0123456789abcdef".to_owned());
    let body = |value: Value| Body::Json { value };
    let plain = Outcome::new(200, vec![], body(serde_json::json!({"n": 1})), None);
    capture.mask_key = other_key.clone();
    set_expected(&mut capture, &plain);
    assert_eq!(capture.mask_key, other_key, "no new mask, so the key stays");
    assert_eq!(capture.expected.body, plain.body);
    let stamped = serde_json::json!({"at": STAMP, "text": STAMP.to_string(), "n": 1});
    let replayed = Outcome::new(200, vec![], body(stamped), None);
    set_expected(&mut capture, &replayed);
    assert_eq!(capture.mask_key, None);
    let Body::Json { value } = &capture.expected.body else {
        panic!("{:?}", capture.expected.body);
    };
    assert!(is_masked(value["at"].as_str().unwrap()), "{value}");
    assert!(is_masked(value["text"].as_str().unwrap()), "{value}");
    assert_eq!(findings(&capture).unwrap(), Vec::<String>::new());
    // The next check: the same time is the same, a real change is found.
    let difference = |now: &Outcome| {
        let end = ReplayEnd::Outcome {
            outcome: now.clone(),
            handled: true,
            peak_memory_bytes: None,
        };
        let comparison = compare::compare(&capture, &end, &[]);
        (comparison.verdict == Verdict::Changed).then_some(comparison.detail)
    };
    assert_eq!(difference(&replayed), None);
    let changed = serde_json::json!({"at": STAMP, "text": STAMP.to_string(), "n": 2});
    let changed = Outcome::new(200, vec![], body(changed), None);
    assert_eq!(difference(&changed).unwrap(), "$.n: 1 became 2");
}

fn findings_in(text: &str) -> Vec<String> {
    scan(&Value::String(text.to_owned()))
}

/// Decision 197: the scan refuses a raw card expiry next to a card, also
/// next to a card that is masked now, and keeps a JWT `exp` claim and
/// `cache_expiry` with no card next to them.
#[test]
fn the_scan_refuses_a_card_expiry_only_next_to_a_card() {
    let mask = Redactor::with_key(reproit_record::config::Redact::default(), None)
        .mask("4242424242424242");
    let value = serde_json::json!({"card": {"number": mask, "exp": "12/30"},
        "claims": {"sub": "7", "exp": "1735689600"}, "cache": {"cache_expiry": "2026-01-01"},
        "url": format!("/pay?number={mask}&exp_month=12"), "plain": "/pay?exp=12"});
    assert_eq!(
        scan(&value),
        [
            "  /card/exp: a value under the secret name exp",
            "  /url: a value under the secret name exp_month",
        ]
    );
}

/// Regression (trial 10): keep wrote `$.card.pan = 5555555555554444` to a
/// kept check and only listed it for review.
#[test]
fn a_card_number_is_refused_as_text_and_as_a_number() {
    assert_eq!(findings_in("5555555555554444"), ["  : card number"]);
    assert_eq!(findings_in("pay 4111 1111 1111 1111"), ["  : card number"]);
    let number = serde_json::json!({"pan": 5_555_555_555_554_444_u64});
    assert_eq!(scan(&number), ["  /pan: card number"]);
    assert_eq!(findings_in("order 1796286916351234"), Vec::<String>::new());
}

/// Regression (decision 249): a typed date whose milliseconds pass the
/// Luhn check is no card, and the same number in a plain field is one.
#[test]
fn a_typed_date_is_no_card_and_a_plain_number_is_one() {
    let value = serde_json::json!({"row": {"at": {"$date_ms": 1_796_652_430_127_u64},
        "big": {"$date": {"$numberLong": "253402300800002"}}},
        "ms": 1_796_652_430_127_u64, "long": {"$numberLong": "4111111111111111"}});
    assert_eq!(
        scan(&value),
        ["  /long/$numberLong: card number", "  /ms: card number"]
    );
}

/// Regression (trial 11): keep accepted a dotted card, a Maestro card,
/// and the brands that the detector did not know. Now (decisions 179
/// and 187) a card is a number of 13 to 19 digits that passes the Luhn
/// check, with one kind of separator.
#[test]
fn every_card_form_is_refused() {
    let card = ["  : card number"];
    for text in [
        "4111.1111.1111.1111",
        "6759649826438453",
        "6759649826438453003",
        // Regression (trial 13): `/` and 2 spaces.
        "4111/1111/1111/1111",
        "4111  1111  1111  1111",
        "5018123456789014",
        "8170123456789012",
        "6500021234567890127",
        // No brand has these prefixes. An ID that passes the Luhn check
        // is refused: the owner chose this false positive.
        "7012345678901232",
        "9012345678901238",
        // Regression (trial 14): URL-encoded spaces, a tab, and an
        // encoded `=` before the number.
        "4000+0566+5566+5556",
        "6011%200009%209013%209424",
        "4111\t1111\t1111\t1111",
        "card%5Bnumber%5D%3D4242424242424242",
    ] {
        assert_eq!(findings_in(text), card, "{text}");
    }
    let numbers = serde_json::json!({"a": 4_111_111_111_111_111_u64,
        "b": 4_111_111_111_111_111.0_f64, "c": 6_759_649_826_438_453_u64,
        "d": 6_759_649_826_438_453_003_u64, "e": 7_012_345_678_901_232_u64});
    assert_eq!(
        scan(&numbers),
        ["a", "b", "c", "d", "e"].map(|key| format!("  /{key}: card number"))
    );
    for text in [
        "4111.11",
        "4.1.1.1",
        "203.0.113.45",
        "1796286916351234",
        "6759649826438454",
        // A Luhn-valid run of 12 digits and one of 20.
        "411111111117",
        "12345678901234567894",
        // A date, a version, and a number that mixes separators.
        "2024/01/15",
        "1.2.3.4",
        "4111 1111-1111.1111",
        "411\t11111\t11111\t111",
    ] {
        assert_eq!(findings_in(text), Vec::<String>::new(), "{text}");
    }
    let numbers = serde_json::json!({"price": 4111.11, "at_us": 1_796_286_916_351_234_u64,
        "short": 411_111_111_117_u64, "neg": -4_111_111_111_111_111_i64});
    assert_eq!(scan(&numbers), Vec::<String>::new());
}

/// Regression (decision 187): a card next to an expiry date or a path
/// segment was kept, because its run failed the card rule as a whole.
#[test]
fn a_card_inside_a_longer_run_is_refused() {
    let card = ["  : card number"];
    for text in [
        "4111 1111 1111 1111 12/25",
        "/cards/4111111111111111/2",
        "2024/01/15 1.2.3.4 4111 1111 1111 1111",
    ] {
        assert_eq!(findings_in(text), card, "{text}");
    }
    for text in ["2024/01/15/2025/02/13", "1.2.3.4.5.6.7.8.9.1.2.3.3"] {
        assert_eq!(findings_in(text), Vec::<String>::new(), "{text}");
    }
}

/// The fields that the recorder writes are not app data, and a time or
/// an ID of 13 to 19 digits passes the Luhn check 1 time in 10. Keep
/// and port must not refuse a capture for them.
#[test]
fn times_and_ids_of_the_recorder_are_not_scanned() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/todo-axum/reproit/kept");
    let path = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
    let text = std::fs::read_to_string(path.path()).unwrap();
    let mut capture = reproit_record::decode_capture(text.as_bytes()).unwrap();
    // Each one passes the Luhn check.
    capture.captured_at_ms = 1_796_303_025_102;
    capture.target.span = Some(reproit_record::Span {
        start_us: 9_999_999_999_999_995,
        end_us: 1_234_567_890_128,
    });
    let clock = reproit_record::Effect::new(
        0,
        reproit_record::Call::Clock {
            source: "wall".into(),
        },
        serde_json::json!({"ok": 1_234_567_890_128_u64}),
    );
    capture.target.effects.push(clock);
    for effect in &mut capture.target.effects {
        effect.at_us = Some(9_999_999_999_999_995);
    }
    let value = serde_json::to_value(&capture).unwrap();
    assert_ne!(scan(&value), Vec::<String>::new());
    assert_eq!(scan(&app_data(value)), Vec::<String>::new());
}

#[test]
fn secrets_are_found_and_masks_are_not() {
    assert_eq!(findings_in("write to alice@gmail.com").len(), 1);
    assert_eq!(
        findings_in("Bearer eyJhbGciOiJIUzI1.eyJzdWIiOiI3.c2lnbmF0dXJlLXZhbHVl").len(),
        2
    );
    let access_key = format!("{}{}", "AKIA", "ABCDEFGHIJKLMNOP");
    assert_eq!(findings_in(&access_key).len(), 1);
    assert_eq!(findings_in("postgres://todo:pw-1@db/todo").len(), 1);
    // A URL mask (decision 350), and a real password with the fake user.
    let url_mask =
        "postgres://redacted:redacted@redacted-0123456789abcdef0123456789abcdef.invalid/redacted";
    assert_eq!(findings_in(url_mask), Vec::<String>::new());
    assert_eq!(findings_in("postgres://redacted:pw-1@db/todo").len(), 1);
    assert_eq!(
        findings_in("redacted-0123456789abcdef0123456789abcdef@redacted.invalid"),
        Vec::<String>::new()
    );
    assert_eq!(
        findings_in("Bearer redacted-0123456789abcdef0123456789abcdef"),
        Vec::<String>::new()
    );
    assert_eq!(findings_in("todo@example.test"), Vec::<String>::new());
    assert_eq!(
        findings_in("postgres://redacted-0123456789abcdef0123456789abcdef.invalid"),
        Vec::<String>::new()
    );
}

/// The README calls these domains test data: an address there is kept,
/// and a domain that only ends with the same letters is not.
#[test]
fn example_domains_are_test_data() {
    for email in [
        "probe.person@corp.example",
        "a@b.test",
        "a@x.invalid",
        "a@localhost.localhost",
        "a@example.com",
        "a@mail.example.org",
        "a@EXAMPLE.NET",
    ] {
        assert_eq!(findings_in(email), Vec::<String>::new(), "{email}");
    }
    for email in ["a@notexample.com", "a@example.com.evil.io", "a@testing.io"] {
        assert_eq!(findings_in(email).len(), 1, "{email}");
    }
}

/// Regression (step 13 adoption trial): keep wrote a check with
/// `qs_SECRET_token_abc123`, `hdr_SECRET_xaccess_999`, `sess_SECRET_777`,
/// and a raw `password_hash`, which have no email, token, or key shape.
#[test]
fn unmasked_values_under_secret_names_are_refused() {
    let mask = "redacted-0123456789abcdef0123456789abcdef";
    let capture = |query: &str, header: &str, session: &str, hash: &str| {
        serde_json::json!({"input": {"path": format!("/me?page=2&access_token={query}"),
            "headers": [["x-access-token", header], ["X-Session-Id", session],
                ["accept", "*/*"]]},
            "rows": [{"id": 1, "password_hash": hash, "token_count": 3}]})
    };
    let raw = capture(
        "qs_SECRET_token_abc123",
        "hdr_SECRET_xaccess_999",
        "sess_SECRET_777",
        "$2b$10$abc",
    );
    let findings = scan(&raw);
    assert_eq!(findings.len(), 4, "{findings:?}");
    for name in [
        "access_token",
        "x-access-token",
        "X-Session-Id",
        "password_hash",
    ] {
        assert!(
            findings.iter().any(|f| f.ends_with(name)),
            "{name}: {findings:?}"
        );
    }
    assert_eq!(scan(&capture(mask, mask, mask, mask)), Vec::<String>::new());
    // Regression: a password hash keeps its shape when masked (hash-masks), and
    // keep refused the masked hash of the acceptance run.
    let hasher = reproit_engine::redact::Redactor::new(reproit_record::config::Redact::default());
    let hash = "$argon2id$v=19$m=65536,t=3,p=4$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";
    let masked = hasher.mask(hash);
    assert!(is_masked(&masked), "{masked}");
    assert_eq!(
        scan(&capture(mask, mask, mask, &masked)),
        Vec::<String>::new()
    );
}

/// The committed example checks pass the scan.
#[test]
fn the_example_checks_hold_no_secret() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    for app in ["todo-axum", "todo-express"] {
        for entry in std::fs::read_dir(root.join(app).join("reproit/kept")).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            let kept = reproit_record::decode_capture(&bytes).unwrap();
            assert_eq!(findings(&kept).unwrap(), Vec::<String>::new());
        }
    }
}

/// The redactor of an example app, with its rules and no key.
fn example_redactor(app: &str) -> Redactor {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let config = Config::load(&root.join(app).join("reproit.toml")).unwrap();
    Redactor::with_key(config.redact, None)
}

/// The example checks are from before default masking (decision 244),
/// so keep masks them once. A check that keep masked does not change
/// when keep masks it again, so keep adds no replay for it.
#[test]
fn redaction_of_a_kept_example_check_changes_it_once() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    for app in ["todo-axum", "todo-express"] {
        let redactor = example_redactor(app);
        for entry in std::fs::read_dir(root.join(app).join("reproit/kept")).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            let kept = reproit_record::decode_capture(&bytes).unwrap();
            let masked = redact_stored(&kept, &redactor).unwrap_or(kept);
            assert_eq!(
                redact_stored(&masked, &redactor),
                None,
                "{app} {}",
                masked.id
            );
        }
    }
}

/// Regression (trial 13, section 8): a capture recorded before the
/// `$.name` rule held a name, and `port --set` stored it as the value
/// before the change. Keep and port now mask the whole check with the
/// rules of today, and the audit holds a mask in place of the old value.
#[test]
fn a_name_from_before_its_rule_is_masked_everywhere() {
    const NAME: &str = "Dag Hammar";
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let entry = std::fs::read_dir(root.join("todo-axum/reproit/kept")).unwrap();
    let bytes = std::fs::read(entry.into_iter().next().unwrap().unwrap().path()).unwrap();
    let mut capture = reproit_record::decode_capture(&bytes).unwrap();
    let body = Body::Json {
        value: serde_json::json!({"name": NAME, "note": "hi"}),
    };
    capture.expected.body = body.clone();
    capture.target.outcome.body = body;
    capture.ported = Some(Ported {
        from: capture.id.clone(),
        changes: vec![PortChange {
            pointer: "/expected/body/value/note".into(),
            before: serde_json::json!(NAME),
            after: serde_json::json!("hi"),
        }],
    });
    let rules = reproit_record::config::Redact {
        fields: vec!["$.name".to_owned().try_into().unwrap()],
        ..reproit_record::config::Redact::default()
    };
    let redactor = Redactor::with_key(rules, None);
    let mut masked = redact_stored(&capture, &redactor).expect("the name is masked");
    audit(&mut masked, &redactor);
    let text = serde_json::to_string(&masked).unwrap();
    assert!(!text.contains("Hammar"), "{text}");
    let change = &masked.ported.as_ref().unwrap().changes[0];
    assert!(is_masked(change.before.as_str().unwrap()), "{change:?}");
    assert_eq!(change.after, "hi", "the value at its place in the check");
    assert_eq!(
        masked.mask_key, None,
        "a mask from another key matches any value"
    );
    // A place that is gone gets a mask, and an added value has no before.
    masked.ported.as_mut().unwrap().changes = vec![PortChange {
        pointer: "/prefix/40/input".into(),
        before: Value::Null,
        after: serde_json::json!({"path": "/users/Dag"}),
    }];
    audit(&mut masked, &redactor);
    let change = &masked.ported.as_ref().unwrap().changes[0];
    assert_eq!(change.before, Value::Null);
    assert!(is_masked(change.after.as_str().unwrap()), "{change:?}");
}

/// Regression (trial 15): a kept check held the card expiry under
/// `card.exp` in clear, with no `[redact]` rule for it. Keep masks the
/// whole check again, and the default rules hide expiry and CVC.
#[test]
fn a_kept_check_holds_no_card_expiry_or_cvc() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let entry = std::fs::read_dir(root.join("todo-axum/reproit/kept")).unwrap();
    let bytes = std::fs::read(entry.into_iter().next().unwrap().unwrap().path()).unwrap();
    let mut capture = reproit_record::decode_capture(&bytes).unwrap();
    let card = serde_json::json!({"card": {"number": "4242424242424242", "exp": "12/30",
        "exp_month": 12, "exp_year": 2030, "cvc": "123", "cvv2": "9876"}});
    capture.target.input = reproit_record::Input::Http {
        method: "POST".into(),
        path: "/orders".into(),
        headers: vec![("content-type".into(), "application/json".into())],
        body: Body::Json { value: card },
    };
    let mut masked = redact_stored(&capture, &example_redactor("todo-axum")).unwrap();
    audit(&mut masked, &example_redactor("todo-axum"));
    let reproit_record::Input::Http { body, .. } = &masked.target.input else {
        panic!("http input expected");
    };
    let Body::Json { value } = body else {
        panic!("json body expected: {body:?}");
    };
    for field in ["number", "exp", "exp_month", "exp_year", "cvc", "cvv2"] {
        let stored = &value["card"][field];
        assert!(stored.as_str().is_some_and(is_masked), "{field}: {value}");
    }
    let text = serde_json::to_string(&masked).unwrap();
    for clear in ["12/30", "4242424242424242"] {
        assert!(!text.contains(clear), "{clear}: {text}");
    }
    assert_eq!(findings(&masked).unwrap(), Vec::<String>::new());
}
