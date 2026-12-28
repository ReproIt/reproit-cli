//! Which live call a recorded call of an exported capture stands for.

use reproit_engine::{CUT, like, likeness};
use reproit_record::{Body, Call, PgStep};

#[test]
fn a_placeholder_stands_for_any_text_and_every_other_byte_must_be_equal() {
    for (recorded, live, want) in [
        ("a = 1", "a = 1", Some(true)),
        ("a = 'str_001'", "a = 'it''s, x'", Some(false)),
        ("a = 'str_001' AND b = 2", "a = 'x' AND b = 2", Some(false)),
        ("a = 'str_001' AND b = 2", "a = 'x' AND b = 3", None),
        ("a = 'str_001'", "b = 'x'", None),
        ("a = 'str_001'", "a = 'x' AND tenant = 'y'", None),
        ("a = 'x'", "a = 'y'", None),
        ("user_1@example.invalid:tok_0123456789abcdef", "ann@corp.dev:s3cret", Some(false)),
        ("to=%2B30000000001&n=1", "to=%2B14155550142&n=1", Some(false)),
        ("to=+30000000001", "to=(415) 555-0142", Some(false)),
        ("count = 1000", "count = 2000", None),
    ] {
        assert_eq!(like(recorded, live), want, "{recorded} / {live}");
    }
    let cut = format!("SELECT 'str_001{CUT}");
    assert_eq!(like(&cut, "SELECT 'a\\' or b' FROM t"), Some(false));
}

#[test]
fn the_call_with_the_most_equal_parts_is_the_most_similar() {
    let call = |sql: &str, params: &[&str]| {
        let params = params.iter().map(|p| Some(Body::Text((*p).to_owned()))).collect();
        let step = PgStep { sql: sql.to_owned(), params, execute: true, ..PgStep::default() };
        Call::Postgres { steps: vec![step] }
    };
    let live = call("SELECT 1 WHERE a = $1 AND b = $2", &["ann", "7"]);
    let near = call("SELECT 1 WHERE a = $1 AND b = $2", &["str_001", "7"]);
    let far = call("SELECT 1 WHERE a = $1 AND b = $2", &["str_001", "str_002"]);
    let other = call("SELECT 1 WHERE a = $1 AND b = $2", &["str_001", "8"]);
    assert!(likeness(&near, &live) > likeness(&far, &live));
    assert!(likeness(&far, &live).is_some());
    assert_eq!(likeness(&other, &live), None);
    let http = |method: &str, url: &str| Call::Http {
        method: method.to_owned(),
        url: url.to_owned(),
        headers: vec![],
        body: Body::default(),
    };
    let recorded = http("GET", "https://host-1.example.invalid/v1/users/str_001?b=str_002&a=1");
    let live = "http://127.0.0.1:9/v1/users/ann?a=1&b=x";
    assert!(likeness(&recorded, &http("GET", live)).is_some());
    assert_eq!(likeness(&recorded, &http("POST", live)), None);
    assert_eq!(likeness(&recorded, &http("GET", "http://h/v1/orders/ann?a=1&b=x")), None);
    assert_eq!(likeness(&recorded, &http("GET", "http://h/v1/users/ann?a=1")), None);
}
