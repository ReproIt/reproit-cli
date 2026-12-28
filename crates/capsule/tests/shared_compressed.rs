//! The compressed cases of `redaction_cases.json`, which the Node and Python tests run too.

use std::collections::BTreeMap;

use reproit_capsule::{Redactor, UNREADABLE};
use reproit_record::{
    Body, Capture, CaptureId, CaptureStatus, ErrorIdentity, FORMAT, HttpRequest, Kind, OpId,
    Origin, Outcome, Ticks,
};
use serde_json::Value;

const CASES: &str = include_str!("redaction_cases.json");

/// The name, the headers, and the base64 body of one case.
type Case = (String, Vec<(String, String)>, String);

#[test]
fn the_shared_compressed_cases() {
    let all: Value = serde_json::from_str(CASES).unwrap();
    let secret = all["compressed_secret"].as_str().unwrap();
    assert_eq!(all["unreadable_mask"].as_str().unwrap(), UNREADABLE);
    for (key, readable) in [("compressed", true), ("unreadable", false)] {
        let rows: Vec<Case> = serde_json::from_value(all[key].clone()).unwrap();
        for (name, headers, data) in rows {
            let mut capture = capture(secret, headers, data);
            Redactor::new(&[], &[]).redact(&mut capture);
            let got = capture.outcome.error.unwrap().message;
            if readable {
                assert!(got.starts_with("login failed for tok_"), "{name}: {got}");
            } else {
                assert_eq!(got, UNREADABLE, "{name}");
            }
        }
    }
}

fn capture(secret: &str, headers_: Vec<(String, String)>, data: String) -> Capture {
    let error = ErrorIdentity {
        kind: "Error".to_owned(),
        message: format!("login failed for {secret}"),
        frame: None,
    };
    let mut outcome = Outcome::new(500, Some(error));
    outcome.capture_reason = Some(format!("no session for {secret}"));
    Capture {
        format: FORMAT,
        id: CaptureId::new(1_700_000_000_000, 7),
        recorded_at_ms: 1_700_000_000_000,
        op_id: OpId::try_from("op1".to_owned()).unwrap(),
        status: CaptureStatus::Failed,
        request: HttpRequest {
            method: "POST".to_owned(),
            target: "/login".to_owned(),
            headers: headers_,
            body: Body::B64(data),
        },
        job: None,
        outcome,
        effects: Vec::new(),
        boot: Vec::new(),
        support: Vec::new(),
        ticks: Ticks::default(),
        trace_id: None,
        parent_op_id: None,
        service: None,
        origin: Origin::Recorded,
        kind: Kind::Failure,
        answers: BTreeMap::new(),
        name: None,
        backend_env: None,
        timezone: None,
        python_hash_seed: None,
        kept_secrets: BTreeMap::new(),
    }
}
