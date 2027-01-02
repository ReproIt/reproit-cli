//! Job captures from the shim `start` to the saved capture and its replay.

use std::collections::BTreeMap;
use std::time::Duration;

use reproit_capsule::{Redactor, masked_inbound, metadata};
use reproit_engine::{Control, Recorder, Replayer};
use reproit_record::{
    Body, Capture, EngineMsg, HttpRequest, HttpResponse, Kind, Limits, Ticks, TraceLink,
};

use crate::common::{capture, local_store, op, outcome};

fn job(headers: &[(&str, &str)], payload: &str) -> HttpRequest {
    HttpRequest {
        method: "JOB".to_owned(),
        target: "/charge".to_owned(),
        headers: headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
        body: Body::Text(payload.to_owned()),
    }
}

fn redacted(redactor: &Redactor, request: HttpRequest) -> Capture {
    let mut cap = capture(vec![], vec![], vec![]);
    cap.request = request;
    cap.split_job();
    redactor.redact(&mut cap);
    cap
}

#[tokio::test]
async fn failed_and_sampled_jobs_are_saved_with_their_trigger() {
    let store = local_store("job");
    let recorder =
        Recorder::new(std::sync::Arc::clone(&store), Redactor::new(&[], &[]), Limits::DEFAULT);
    recorder.set_sample_success(Duration::from_secs(60));
    let start = |id| recorder.start(op(id), job(&[("id", "7")], "{\"n\":1}"), TraceLink::default());
    assert_eq!(start("a"), EngineMsg::Ok { capture_response: true, no_wait: false });
    recorder.end(op("a"), outcome(500), Ticks::default());
    start("b");
    let mut passed = outcome(200);
    let body = Body::Text("{\"paid\":true}".to_owned());
    passed.response = Some(HttpResponse { status: 200, headers: vec![], body: body.clone() });
    recorder.end(op("b"), passed, Ticks::default());
    recorder.flush().await;
    let mut kinds = Vec::new();
    for id in store.list().await.unwrap() {
        let saved = store.load(&id).await.unwrap();
        let trigger = saved.job.as_ref().unwrap();
        assert_eq!((trigger.name.as_str(), trigger.metadata.len()), ("charge", 1));
        assert_eq!(trigger.payload, Body::Text("{\"n\":1}".to_owned()));
        assert!(saved.request.body.is_empty() && saved.request.headers.is_empty());
        if saved.kind == Kind::Success {
            assert_eq!(saved.outcome.response.as_ref().unwrap().body, body);
        }
        kinds.push(saved.kind);
    }
    assert!(kinds.contains(&Kind::Failure) && kinds.contains(&Kind::Success), "{kinds:?}");
}

#[test]
fn secrets_leave_the_payload_and_the_metadata() {
    let headers = [
        ("authorization", "Bearer live-bearer-1"),
        ("apiKey", "live-apikey-2"),
        ("note", "sk_live_abcdef123"),
        ("id", "m-1"),
    ];
    let request =
        job(&headers, r#"{"kwargs":{"password":"live-pass-3","n":1},"k":"live-apikey-2"}"#);
    let cap = redacted(&Redactor::new(&[], &[]), request.clone());
    let text = String::from_utf8(cap.to_json().unwrap()).unwrap();
    for secret in ["live-bearer-1", "live-apikey-2", "sk_live_abcdef123", "live-pass-3"] {
        assert!(!text.contains(secret), "{secret} is in {text}");
    }
    let trigger = cap.job.as_ref().unwrap();
    assert_eq!(trigger.metadata[3], ("id".to_owned(), "m-1".to_owned()));
    // One secret has one placeholder, so a lookup by the key still matches in replay.
    assert!(trigger.payload.as_text().unwrap().contains(&trigger.metadata[1].1));
    assert!(masked_inbound(&cap));

    let kept = redacted(&Redactor::new(&[], &[]).keep_inbound(), request.clone());
    assert_eq!(kept.inbound(), (&request.headers[..], &request.body));
    assert!(!masked_inbound(&kept));
}

#[test]
fn cloud_groups_a_job_by_its_name() {
    let redactor = Redactor::new(&[], &[]);
    let meta = metadata(&redactor, &redacted(&redactor, job(&[], "{}")));
    assert_eq!(
        (meta["route"].as_str(), meta["kind"].as_str()),
        (Some("job:charge"), Some("failure"))
    );
    assert!(!meta.to_string().contains("JOB"), "{meta}");
}

#[test]
fn replay_gives_the_payload_and_metadata_to_the_job_op_only() {
    let mut cap = capture(vec![], vec![], vec![]);
    cap.request = job(&[("id", "m-1")], "{\"n\":1}");
    cap.split_job();
    let replayer = Replayer::new(cap.clone(), BTreeMap::new());
    let trigger = cap.job.unwrap();
    let start = |id| match replayer.start(op(id), cap.request.clone(), TraceLink::default()) {
        EngineMsg::Ticks { payload, metadata, .. } => (payload, metadata),
        other => panic!("{other:?}"),
    };
    assert_eq!(start("other"), (None, vec![]));
    assert!(!replayer.started());
    assert_eq!(start("op1"), (Some(trigger.payload), trigger.metadata));
    assert!(replayer.started());
    let second = replayer.start(op("op1"), cap.request.clone(), TraceLink::default());
    assert!(matches!(second, EngineMsg::Error { .. }), "a second process ran the job: {second:?}");
}
