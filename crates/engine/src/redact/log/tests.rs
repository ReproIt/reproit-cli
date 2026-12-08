use reproit_record::config::Redact;
use reproit_record::{Body, Input};
use serde_json::{Value, json};

use super::*;
use crate::redact::checked_key;
use crate::test_support::{capture_with, http_input};

const EMAIL: &str = "Jane.Doe@corp.io";
const PHONE: &str = "+1 415 555 0100";
const CARD: &str = "4111 1111 1111 1111";
const TOKEN: &str = "sk_live_4eC39HqLyjWDarjtT1zdp7dc";

fn redactor() -> Redactor {
    Redactor::with_key(Redact::default(), checked_key(&[7; 32]).ok())
}

/// The masks that a capture of the same values holds.
fn capture_masks(redactor: &Redactor) -> Value {
    let body = json!({"email": EMAIL, "customer_name": "Jane  Doe", "phone": PHONE});
    let capture = redactor.redact(capture_with(
        http_input("POST", "/c", body),
        vec![],
        json!({}),
    ));
    let body = capture.operations().find_map(|op| match &op.input {
        Input::Http {
            body: Body::Json { value },
            ..
        } => Some(value.clone()),
        _ => None,
    });
    body.unwrap()
}

/// Trial 21: a pino error log held a customer email.
#[test]
fn a_pino_line_is_masked_in_its_message_and_fields_and_keeps_its_form() {
    let redactor = redactor();
    let line = format!(
        r#"{{"level":50,"time":1765100000000,"pid":7,"msg":"customer {EMAIL} paid with {CARD}","phone":"{PHONE}","customer_name":"Jane Doe","password":"hunter22","auth":"Bearer {TOKEN}","note":"call back","count":3}}"#
    ) + "\n";
    let out = redactor.mask_log(&line).unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let captured = capture_masks(&redactor);
    let msg = parsed["msg"].as_str().unwrap();
    assert!(
        msg.starts_with("customer ") && msg.contains(" paid with "),
        "{msg}"
    );
    assert!(msg.contains(captured["email"].as_str().unwrap()), "{msg}");
    assert_eq!(parsed["phone"], captured["phone"]);
    assert_eq!(parsed["customer_name"], captured["customer_name"]);
    for raw in [EMAIL, PHONE, CARD, TOKEN, "Jane Doe", "hunter22", "4111"] {
        assert!(!out.contains(raw), "{raw} in {out}");
    }
    // Decision 294: a field that no rule names gets default masking.
    assert!(is_masked(parsed["note"].as_str().unwrap()), "{out}");
    assert_eq!(parsed["count"], 3);
    // The keys keep their order, and the line its end.
    let keys = r#"{"level":50,"time":1765100000000,"pid":7,"msg":"customer "#;
    assert!(out.starts_with(keys) && out.ends_with("}\n"), "{out}");
}

#[test]
fn a_tracing_text_line_is_masked_by_name_and_shape() {
    let redactor = redactor();
    let line = format!(
        "2026-12-07T10:00:00.123456Z ERROR app::orders: charge failed for {EMAIL} \
         user_name=\"Jane Doe\" password=hunter22 phone={PHONE:?} card=\"{CARD}\" \
         url=postgres://app:s3cretpw@db/orders token={TOKEN} order_id=8812 status=402\n"
    );
    let out = redactor.mask_log(&line).unwrap();
    for raw in [
        EMAIL, PHONE, CARD, TOKEN, "Jane Doe", "hunter22", "s3cretpw",
    ] {
        assert!(!out.contains(raw), "{raw} in {out}");
    }
    let captured = capture_masks(&redactor);
    let kept = "2026-12-07T10:00:00.123456Z ERROR app::orders: charge failed for ";
    assert!(out.starts_with(kept), "{out}");
    assert!(out.contains(captured["email"].as_str().unwrap()), "{out}");
    let name = format!(
        "user_name=\"{}\"",
        captured["customer_name"].as_str().unwrap()
    );
    assert!(out.contains(&name), "{out}");
    assert!(out.contains("url=postgres://app:redacted-"), "{out}");
    assert!(out.ends_with(" order_id=8812 status=402\n"), "{out}");
}

/// The fmt output colors field names when it writes to a terminal.
#[test]
fn a_colored_line_is_masked_and_a_line_with_no_hit_is_left_alone() {
    let redactor = redactor();
    let line = "\x1b[31mERROR\x1b[0m failed \x1b[3mpassword\x1b[0m\x1b[2m=\x1b[0mhunter22\n";
    let out = redactor.mask_log(line).unwrap();
    assert!(out.starts_with("ERROR failed password=redacted-"), "{out}");
    let plain = [
        "\x1b[32m INFO\x1b[0m listening on 0.0.0.0:8080\n",
        r#"{"level":30,"time":1765100000000,"msg":"request completed","responseTime":12.5}"#,
        "GET /orders/8812 200 12ms trace=4bf92f3577b34da6a3ce929d0e0e4736\n",
        "basic settings loaded, bearer of news\n",
    ];
    for line in plain {
        assert_eq!(redactor.mask_log(line), None, "{line}");
    }
}

#[test]
fn a_card_number_by_name_and_a_huge_line_are_masked_and_a_time_stays() {
    let redactor = redactor();
    // 1765100000014 passes the Luhn check, as a pino time can.
    let line = r#"{"time":1765100000014,"msg":"paid","card_number":4111111111111111}"#;
    let out = redactor.mask_log(line).unwrap();
    assert!(!out.contains("4111111111111111"), "{out}");
    assert!(out.contains(r#""time":1765100000014"#), "{out}");
    assert_eq!(
        redactor.mask_log(r#"{"time":1765100000014,"msg":"ok"}"#),
        None
    );
    let huge = format!("{EMAIL} {}", "x".repeat(LINE_BYTES));
    assert!(
        redactor
            .mask_log(&huge)
            .unwrap()
            .contains("over the mask limit")
    );
}

#[test]
fn raw_app_logs_is_a_setting() {
    assert!(redactor().masks_app_logs());
    let rules: Redact = serde_json::from_value(json!({"app_logs": "raw"})).unwrap();
    assert!(!Redactor::with_key(rules, None).masks_app_logs());
}

/// The cost of one log line (decision 257), in a release build. Run with
/// `cargo test -p reproit-engine --release --lib -- --ignored log_line_cost
/// --nocapture`.
#[test]
#[ignore = "a micro benchmark"]
fn log_line_cost() {
    use std::hint::black_box;
    use std::time::Instant;
    const ROUNDS: u32 = 200_000;
    let redactor = redactor();
    let lines = [
        r#"{"level":30,"time":1765100000000,"pid":7,"hostname":"api-7f9c","reqId":"req-1a","req":{"method":"GET","url":"/orders/8812"},"msg":"request completed","responseTime":12.5}"#.to_owned() + "\n",
        "2026-12-07T10:00:00.123456Z  INFO app::orders: order shipped order_id=8812 items=3 total_cents=4599\n".to_owned(),
        // The sqlx line that todo-axum writes for most requests.
        "2026-12-07T20:19:23.27Z DEBUG sqlx::query: summary=\"SELECT done, archived FROM …\" db.statement=\"\\n\\nSELECT done, archived FROM todos WHERE user_id = $1\\n\" rows_affected=20 rows_returned=20 elapsed=513.65µs elapsed_secs=0.00051365\n".to_owned(),
        format!(r#"{{"level":50,"time":1765100000000,"pid":7,"hostname":"api-7f9c","msg":"charge failed for {EMAIL}"}}"#) + "\n",
        format!("2026-12-07T10:00:00.123456Z ERROR app::orders: charge failed email={EMAIL} password=hunter22 phone={PHONE:?}\n"),
    ];
    for line in &lines {
        let start = Instant::now();
        for _ in 0..ROUNDS {
            black_box(redactor.mask_log(black_box(line)));
        }
        let changed = redactor.mask_log(line).is_some();
        println!(
            "{:?} per line, changed {changed}: {}",
            start.elapsed() / ROUNDS,
            line.trim_end()
        );
    }
}

/// The word scan runs on bytes: a char of more than one byte ends a word as
/// an ASCII separator does, and a line with no secret word finds none.
#[test]
fn secret_words_are_found_next_to_multibyte_chars() {
    let line = format!("é{TOKEN}… Bearer ÿAbc123xyz9 key=…ghp_short ü→postgres://u:pw-9@db/x");
    let found: Vec<&str> = secret_words(&line).into_iter().map(|r| &line[r]).collect();
    assert_eq!(found, [TOKEN, "Abc123xyz9", "pw-9"]);
    let sqlx = "DEBUG sqlx::query: summary=\"UPDATE todos SET done …\" \
        db.statement=\"\\n\\nUPDATE todos SET done = $3 WHERE user_id = $2\\n\" elapsed=513.65µs";
    assert_eq!(secret_words(sqlx), Vec::<Range<usize>>::new());
}

const NAME: &str = "Nora Trial";
const ADDRESS: &str = "12 Elm Street, Springfield";

/// Asserts that `out` holds no raw name or address and keeps `kept`.
fn fields_masked(out: &str, kept: &[&str]) {
    for raw in [NAME, ADDRESS] {
        assert!(!out.contains(raw), "{raw} in {out}");
    }
    for part in kept {
        assert!(out.contains(part), "{part} not in {out}");
    }
}

/// Decision 294: each string field of a structured line gets default
/// masking, as a capture value does. The message words, numbers, and the
/// logger's own fields stay.
#[test]
fn structured_log_fields_get_default_masking() {
    let redactor = redactor();
    let pino = format!(
        r#"{{"level":50,"time":1765100000000,"pid":7,"hostname":"api host 7","reqId":"req-1","req":{{"method":"GET","url":"/customers/{NAME}?city={ADDRESS}"}},"name":"{NAME}","address":"{ADDRESS}","count":3,"msg":"order shipped late"}}"#
    );
    let out = redactor.mask_log(&pino).unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let kept = [r#""hostname":"api host 7""#, r#""count":3"#];
    fields_masked(&out, &[kept[0], kept[1], r#""msg":"order shipped late""#]);
    for field in ["name", "address"] {
        assert!(is_masked(parsed[field].as_str().unwrap()), "{out}");
    }
    // The URL is masked as a capture's path is: part by part.
    let url = parsed["req"]["url"].as_str().unwrap();
    assert!(url.starts_with("/customers/redacted-"), "{url}");
    assert!(url.contains("?city=redacted-"), "{url}");
    assert_eq!(parsed["req"]["method"], "GET");

    // winston: the SDK gives the info object and its `%s` arguments.
    let winston = format!(
        r#"{{"fields":{{"level":"error","message":"order shipped late","name":"{NAME}","meta":{{"address":"{ADDRESS}","count":3}}}},"splat":["{NAME}"]}}"#
    );
    let out = redactor.mask_log(&winston).unwrap();
    fields_masked(&out, &[r#""message":"order shipped late""#, r#""count":3"#]);

    // tracing fmt: each `name=value` field.
    let line = format!(
        "2026-12-07T10:00:00.123456Z  INFO app::orders: order shipped late \
         name={NAME:?} address={ADDRESS:?} count=3 status=ok\n"
    );
    let out = redactor.mask_log(&line).unwrap();
    let start = "2026-12-07T10:00:00.123456Z  INFO app::orders: order shipped late name=";
    fields_masked(&out, &[start, " count=3 status=ok\n"]);
}

/// `[redact] keep` keeps a log field by name.
#[test]
fn a_kept_name_stays_in_a_log_line() {
    let rules: Redact = serde_json::from_value(json!({"keep": ["$.plan"]})).unwrap();
    let redactor = Redactor::with_key(rules, checked_key(&[7; 32]).ok());
    let line = format!(r#"{{"name":"{NAME}","plan":"Gold Plus Annual"}}"#);
    let out = redactor.mask_log(&line).unwrap();
    assert!(
        !out.contains(NAME) && out.contains("Gold Plus Annual"),
        "{out}"
    );
}
