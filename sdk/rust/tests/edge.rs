//! The `edge` recorder writes what the proxy writes: the engine opens, parses, and redacts the
//! same way, and the upload follows the Cloud flow.
#![cfg(feature = "edge")]
#![allow(clippy::unused_async_trait_impl)] // The fake Transport answers at once.

use std::sync::Mutex;

use regex::Regex;
use reproit::edge::{EdgeError, EdgeOp, EdgeRecorder, SealedCapture, Transport};
use reproit_capsule::metadata;
use reproit_engine::{Cipher, Redactor};
use reproit_record::{Body, Call, Capture};
use serde_json::{Value, json};

const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const BEARER: &str = "sekret-bearer-token-123";
const COOKIE: &str = "cookiesecret-abcdef";
const PASSWORD: &str = "hunter2-password";
const QUERY: &str = "querysecretvalue1234";
const FLAG: &str = "flagsecret-value-77";
const SECRETS: [&str; 5] = [BEARER, COOKIE, PASSWORD, QUERY, FLAG];
const URL: &str = "https://pay.example.com/charge?b=2&a=1&token=querysecretvalue1234";

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect()
}

fn recorder() -> EdgeRecorder {
    EdgeRecorder::new(KEY, "https://cloud.example.com/", "org_key_1", "api").unwrap()
}

fn inbound() -> Vec<(String, String)> {
    pairs(&[
        ("authorization", "Bearer sekret-bearer-token-123"),
        ("cookie", "session=cookiesecret-abcdef; lang=en"),
        ("x-reproit-op", "op1"),
        ("x-reproit-trace", "trace1"),
    ])
}

const BODY: &str = r#"{"name":"ann","password":"hunter2-password"}"#;

/// A failed op with secrets in the request, an outbound call that reuses one, and ticks.
fn failed_op() -> EdgeOp {
    let target = "/orders/7?token=querysecretvalue1234";
    let mut op = recorder().start("post", target, &inbound(), BODY.as_bytes(), 1_800_000_000_000.0);
    let out_headers = pairs(&[
        ("authorization", "Bearer sekret-bearer-token-123"),
        ("connection", "close"),
        ("x-reproit-op", "op1"),
    ]);
    let reply = br#"{"ok":false}"#;
    op.record_http("POST", URL, &out_headers, b"{}", 502, &pairs(&[("a", "b")]), reply);
    op.record_http("GET", "https://api.example.com/x?b=2&a=1", &[], b"", 200, &[], b"hi");
    op.clock(1_800_000_000_005.0);
    let _ = (op.rand(), op.uuid());
    op.record_value("flags", json!({"api_key": FLAG, "on": true}));
    op.record_auth(json!({"sub": "u1"}));
    op
}

fn error() -> EdgeError {
    let message = format!("charge failed for {BEARER}");
    EdgeError { kind: "PayError".into(), message, frame: Some("pay.rs:9".into()) }
}

fn open(sealed: &SealedCapture) -> (String, Capture) {
    let plain = Cipher::from_hex(KEY).unwrap().open(&sealed.bytes).unwrap();
    (String::from_utf8(plain.clone()).unwrap(), Capture::from_json(&plain).unwrap())
}

#[test]
fn sealed_capture_opens_validates_and_holds_no_secret() {
    let sealed = failed_op().finish(502, Some(error())).unwrap();
    let (text, capture) = open(&sealed);
    for secret in SECRETS {
        assert!(!text.contains(secret), "{secret} leaked");
        assert!(!sealed.metadata.to_string().contains(secret));
    }
    assert!(sealed.bytes.starts_with(b"RPIT1"));
    assert_eq!(capture.id.to_string(), sealed.id);
    assert_eq!(capture.request.method, "POST");
    assert_eq!((capture.ticks.clock.len(), capture.ticks.rand.len()), (1, 1));
    // The clean call keeps its key. The secret call got its key from the placeholders.
    let plain = Call::Http {
        method: "GET".into(),
        url: "https://api.example.com/x?b=2&a=1".into(),
        headers: vec![],
        body: Body::Text(String::new()),
    };
    assert_eq!(capture.effects[1].key, plain.key());
    assert_eq!(capture.effects[0].key, capture.effects[0].call.key());
    let Call::Http { url, headers, .. } = &capture.effects[0].call else { panic!("not http") };
    assert!(url.contains("token=tok_"), "{url}");
    assert!(headers.iter().all(|(n, _)| n == "authorization"), "{headers:?}");
}

/// Placeholders differ per key, so each becomes `tok_<n>` in order of first appearance.
fn normalize(mut capture: Value) -> Value {
    for effect in capture["effects"].as_array_mut().unwrap() {
        effect.as_object_mut().unwrap().remove("key");
    }
    let (text, mut seen) = (capture.to_string(), Vec::new());
    let tok = Regex::new(r"tok_[0-9a-f]{16}").unwrap();
    let text = tok.replace_all(&text, |c: &regex::Captures| {
        let at = seen.iter().position(|s| *s == c[0]).unwrap_or_else(|| {
            seen.push(c[0].to_owned());
            seen.len() - 1
        });
        format!("tok_{at}")
    });
    serde_json::from_str(&text).unwrap()
}

#[test]
fn redaction_matches_the_engine() {
    let sealed = failed_op().finish(502, Some(error())).unwrap();
    let (_, sdk) = open(&sealed);
    let call = json!({"http": {"method": "POST", "url": URL, "headers": [
        ["authorization", "Bearer sekret-bearer-token-123"]], "body": {"text": "{}"}}});
    let reply = |status: u16, body: &str, headers: Value| {
        json!({"http": {"status": status, "headers": headers,
        "body": {"text": body}}})
    };
    let get = json!({"http": {"method": "GET", "url": "https://api.example.com/x?b=2&a=1",
        "headers": [], "body": {"text": ""}}});
    let raw = json!({
        "format": 1, "id": sealed.id, "recorded_at_ms": 1_800_000_000_000_u64, "op_id": "op1",
        "status": "failed",
        "request": {"method": "POST", "target": "/orders/7?token=querysecretvalue1234",
            "headers": inbound(), "body": {"text": BODY}},
        "outcome": {"status": 502, "error": {"kind": "PayError", "frame": "pay.rs:9",
            "message": format!("charge failed for {BEARER}")}},
        "effects": [
            {"key": "http:post:000000000000", "call": call,
             "reply": reply(502, r#"{"ok":false}"#, json!([["a", "b"]]))},
            {"key": "http:get:000000000000", "call": get, "reply": reply(200, "hi", json!([]))}],
        "boot": [], "support": [],
        "ticks": {"clock": sdk.ticks.clock, "rand": sdk.ticks.rand, "uuid": sdk.ticks.uuid,
            "env": {}, "auth": [{"sub": "u1"}],
            "values": {"flags": [{"api_key": FLAG, "on": true}]}},
        "trace_id": "trace1", "service": "api", "timezone": "UTC"});
    let mut engine: Capture = serde_json::from_value(raw).unwrap();
    Redactor::new(&[], &[]).redact(&mut engine);
    engine.validate(reproit_record::Limits::DEFAULT).unwrap();
    let (sdk, engine) = (serde_json::to_value(&sdk).unwrap(), serde_json::to_value(&engine));
    assert_eq!(normalize(sdk), normalize(engine.unwrap()));
}

#[test]
fn metadata_equals_the_engine() {
    for status in [502, 200] {
        let mut op = failed_op();
        op.capture_now("total mismatch 42 for token=abcdef123456");
        let error = (status == 502).then(error);
        let sealed = op.finish(status, error).unwrap();
        let (_, capture) = open(&sealed);
        assert_eq!(sealed.metadata, metadata(&Redactor::new(&[], &[]), &capture));
    }
}

#[test]
fn success_and_over_limit_ops_make_no_capture() {
    let op = recorder().start("GET", "/ok", &[], b"", 1.0e12);
    assert!(op.finish(200, None).is_none());
    let mut op = recorder().start("GET", "/x", &[], b"", 1.0e12);
    for _ in 0..2_001 {
        op.record_http("GET", "https://a.example.com/", &[], b"", 200, &[], b"");
    }
    assert!(op.finish(500, None).is_none());
    let mut op = recorder().start("GET", "/x", &[], b"", 1.0e12);
    op.assert(true, "fine");
    assert!(op.finish(404, None).is_none());
    let mut op = recorder().start("GET", "/x", &[], b"", 1.0e12);
    op.unreachable("never");
    assert!(op.finish(200, None).is_some());
}

type Seen = Vec<(String, String, Vec<(String, String)>, usize)>;

struct Fake {
    seen: Mutex<Seen>,
    fail_on: Option<&'static str>,
    /// The request at this place, from 0, gets this status.
    answer: (usize, u16),
}

impl Transport for Fake {
    async fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<(u16, Vec<u8>), String> {
        let call = (method.to_owned(), url.to_owned(), headers.to_vec(), body.len());
        let mut seen = self.seen.lock().unwrap();
        seen.push(call);
        let status = if seen.len() == self.answer.0 + 1 { self.answer.1 } else { 200 };
        if self.fail_on == Some(method) {
            return Err("network down".into());
        }
        Ok((status, br#"{"url":"https://bucket.example.com/b?X-Amz-Signature=abc"}"#.to_vec()))
    }
}

#[tokio::test]
async fn upload_follows_the_three_step_flow_and_fails_open() {
    let sealed = failed_op().finish(502, Some(error())).unwrap();
    let (len, id) = (sealed.bytes.len(), sealed.id.clone());
    let fake = Fake { seen: Mutex::new(Vec::new()), fail_on: None, answer: (0, 200) };
    recorder().upload(sealed, &fake).await.unwrap();
    let seen = fake.seen.lock().unwrap().clone();
    let steps: Vec<_> = seen.iter().map(|(m, u, _, _)| (m.as_str(), u.as_str())).collect();
    assert_eq!(
        steps,
        [
            ("POST", "https://cloud.example.com/v1/captures/upload-url"),
            ("PUT", "https://bucket.example.com/b?X-Amz-Signature=abc"),
            ("POST", "https://cloud.example.com/v1/captures"),
        ]
    );
    let bearer = ("authorization".to_owned(), "Bearer org_key_1".to_owned());
    assert!(seen[0].2.contains(&bearer) && seen[2].2.contains(&bearer));
    assert!(seen[1].2.is_empty(), "the presigned PUT carries no API key");
    assert_eq!(seen[1].3, len);
    assert!(seen[0].3 > 0 && id.starts_with("f-"));
    for method in ["POST", "PUT"] {
        let sealed = failed_op().finish(502, Some(error())).unwrap();
        let fake = Fake { seen: Mutex::new(Vec::new()), fail_on: Some(method), answer: (0, 200) };
        let err = recorder().upload(sealed, &fake).await.unwrap_err();
        assert!(err.contains("network down") && !err.contains("Signature"), "{err}");
    }
}

const REVOKED: &str = "REPROIT_API_KEY is invalid or revoked (401). Create a new key at \
    https://cloud.example.com/app/settings.";
const NO_PLAN: &str = "this org has no Team subscription (402), so captures are not uploaded. \
    Subscribe at https://cloud.example.com/app/settings.";
const CI_KEY: &str = "a ci key cannot upload captures (403). Use an ingest key in production.";

#[test]
fn a_capture_key_may_end_in_a_newline_and_a_bad_one_says_that_capture_is_off() {
    let new = |key: &str| EdgeRecorder::new(key, "https://cloud.example.com", "k", "api");
    assert!(new(&format!(" {KEY} \r\n")).is_ok());
    for bad in ["", "zz", &KEY[2..]] {
        assert_eq!(
            new(bad).unwrap_err(),
            "capture is OFF: REPROIT_KEY is missing or is not 64 hex characters. Copy it from \
             .reproit/local.key."
        );
    }
}

#[tokio::test]
async fn a_409_is_success_and_a_refusal_says_what_to_do() {
    let cases = [
        (0, 409, 1, None),
        (2, 409, 3, None),
        (0, 302, 1, Some("upload-url: HTTP 302")),
        (0, 401, 1, Some(REVOKED)),
        (0, 402, 1, Some(NO_PLAN)),
        (2, 403, 3, Some(CI_KEY)),
        // The bucket refuses a presigned URL, not the API key.
        (1, 401, 2, Some("PUT: HTTP 401")),
        (1, 403, 2, Some("PUT: HTTP 403")),
        (1, 409, 2, Some("PUT: HTTP 409")),
    ];
    for (at, status, calls, expected) in cases {
        let sealed = failed_op().finish(502, Some(error())).unwrap();
        let fake = Fake { seen: Mutex::new(Vec::new()), fail_on: None, answer: (at, status) };
        let result = recorder().upload(sealed, &fake).await;
        assert_eq!(result.err().as_deref(), expected, "{status} at {at}");
        assert_eq!(fake.seen.lock().unwrap().len(), calls, "{status} at {at}");
    }
}

#[test]
fn a_value_or_claims_that_are_too_deep_are_marked_and_the_capture_stays() {
    let nested = |depth| (0..depth).fold(json!(0), |inner, _| Value::Array(vec![inner]));
    let mut op = recorder().start("get", "/deep", &[], b"", 1_800_000_000_000.0);
    for depth in [100, 101, 100_000] {
        op.record_value("v", nested(depth));
    }
    op.record_auth(nested(100_000));
    let (_, capture) = open(&op.finish(500, None).unwrap());
    let marker = json!({"reproit_unrecorded": "it is nested deeper than 100 levels"});
    assert_eq!(capture.ticks.values["v"], [nested(100), marker.clone(), marker]);
    assert_eq!(capture.ticks.auth, [Value::Null]);
}
