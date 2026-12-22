//! The job trigger of a capture: its JSON, its limits, and captures from before it.

use reproit_record::{Body, Capture, JobTrigger, Limits, RecordError};
use serde_json::{Value, json};

fn capture(request: &Value) -> Capture {
    let json = json!({"format": 1, "id": "f-1797166492921-18bb0d50", "op_id": "op",
        "recorded_at_ms": 1, "request": request, "outcome": {"status": 500, "error": null},
        "effects": [], "boot": [], "support": [], "ticks": {}});
    Capture::from_json(&serde_json::to_vec(&json).unwrap()).unwrap()
}

/// What a shim sends in `start`, and what a capture from before the trigger holds.
fn job_request() -> Value {
    json!({"method": "JOB", "target": "/charge", "headers": [["id", "m-1"]],
        "body": {"text": "{\"n\":1}"}})
}

/// An HTTP capture keeps its exact bytes, so an older `reproit` reads it and a hash still fits.
#[test]
fn http_captures_have_no_job_in_their_json() {
    let http = capture(&json!({"method": "GET", "target": "/x?a=1", "headers": [["a", "b"]],
        "body": {"text": ""}}));
    let before = http.to_json().unwrap();
    assert!(!String::from_utf8(before.clone()).unwrap().contains("job"));
    let mut same = http.clone();
    same.split_job();
    same.merge_job();
    assert_eq!(same.to_json().unwrap(), before);
    assert_eq!((http.is_job(), http.job_name(), http.route().as_str()), (false, None, "GET /x"));
}

#[test]
fn a_job_moves_to_its_trigger_and_reads_the_same_as_an_old_capture() {
    let old = capture(&job_request());
    let mut new = old.clone();
    new.split_job();
    let trigger = JobTrigger {
        name: "charge".to_owned(),
        payload: Body::from_bytes(br#"{"n":1}"#),
        metadata: vec![("id".to_owned(), "m-1".to_owned())],
    };
    assert_eq!(new.job, Some(trigger));
    let json: Value = serde_json::from_slice(&new.to_json().unwrap()).unwrap();
    assert_eq!(json["format"], 1);
    let want = json!({"name": "charge", "payload": {"text": "{\"n\":1}"},
        "metadata": [["id", "m-1"]]});
    assert_eq!(json["job"], want);
    let back = Capture::from_json(&new.to_json().unwrap()).unwrap();
    assert_eq!(back, new);
    for c in [&old, &new] {
        assert_eq!((c.is_job(), c.job_name()), (true, Some("charge")));
        assert_eq!(c.route(), "job:charge");
        assert_eq!(c.inbound(), old.inbound());
    }
    new.merge_job();
    assert_eq!(new, old);
}

#[test]
fn bad_triggers_are_refused_and_the_payload_and_metadata_share_one_limit() {
    let mut good = capture(&job_request());
    good.split_job();
    let edit = |f: &dyn Fn(&mut JobTrigger)| {
        let mut c = good.clone();
        f(c.job.as_mut().unwrap());
        c.request.target = format!("/{}", c.job.as_ref().unwrap().name);
        c.validate(Limits { max_body_bytes: 64, ..Limits::DEFAULT })
    };
    // The metadata `id` = `m-1` takes 5 bytes.
    assert!(edit(&|j| j.payload = Body::Text("x".repeat(59))).is_ok());
    let over = edit(&|j| j.payload = Body::Text("x".repeat(60)));
    assert!(matches!(over, Err(RecordError::TooLarge { .. })), "{over:?}");
    assert!(edit(&|j| j.name = "n".repeat(256)).is_ok());
    for bad in [String::new(), "n".repeat(257), "a\nb".to_owned()] {
        assert!(edit(&|j| j.name.clone_from(&bad)).is_err(), "{bad:?}");
    }
    let mut other = good.clone();
    other.request.target = "/refund".to_owned();
    assert!(other.validate(Limits::DEFAULT).is_err(), "the names differ");
    let mut http = good.clone();
    http.request.method = "GET".to_owned();
    assert!(http.validate(Limits::DEFAULT).is_err(), "a request has no trigger");
    let mut twice = good;
    twice.request.body = Body::from_bytes(b"x");
    assert!(twice.validate(Limits::DEFAULT).is_err(), "two payloads");
}
