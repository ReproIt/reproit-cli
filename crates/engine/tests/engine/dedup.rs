use std::sync::Arc;
use std::time::Duration;

use reproit_engine::{Cipher, Control, Recorder, Sink, Store, route_shape};
use reproit_record::{Body, HttpResponse, Kind, Ticks, TraceLink};

use crate::common::{
    fail, local_store, op, outcome, recorder, recorder_over, request, request_to, temp_dir,
};

#[tokio::test]
async fn cooldown_writes_one_capture_per_failure_shape() {
    let store = local_store("dedup");
    let recorder = recorder_over(&store);
    recorder.set_cooldown(Duration::from_secs(1));
    fail(&recorder, "a", 500, None);
    // The same shape inside the cooldown is held back and counted.
    fail(&recorder, "b", 500, None);
    // A different status or a different capture reason is a new shape.
    fail(&recorder, "c", 502, None);
    fail(&recorder, "d", 200, Some("total mismatch"));
    fail(&recorder, "e", 200, Some("stock below zero"));
    fail(&recorder, "f", 200, Some("stock below zero"));
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (4, 2));
    // After the cooldown the same shape is captured again.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    fail(&recorder, "g", 500, None);
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (5, 2));
    assert_eq!(store.list().await.unwrap().len(), 5);
}

#[tokio::test]
async fn zero_cooldown_writes_every_failure() {
    let recorder = recorder();
    recorder.set_cooldown(Duration::ZERO);
    for id in ["a", "b", "c"] {
        fail(&recorder, id, 500, None);
    }
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (3, 0));
}

/// Ends op `id` with `status`, under the trace `trace`.
fn fail_in_trace(recorder: &Recorder, id: &str, trace: &str) {
    let trace = reproit_record::TraceId::try_from(trace.to_owned()).ok();
    recorder.start(op(id), request(), TraceLink { trace, parent: None });
    recorder.end(op(id), outcome(500), Ticks::default());
}

#[tokio::test]
async fn traced_storm_with_unique_trace_ids_writes_one_capture() {
    // Behind Envoy or OTel every request has its own traceparent, so the trace must not split
    // the storm into one capture per request.
    let recorder = recorder();
    recorder.set_cooldown(Duration::from_secs(60));
    for i in 0..100 {
        fail_in_trace(&recorder, &format!("s{i}"), &format!("trace-{i:032x}"));
    }
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (1, 99));
}

#[tokio::test]
async fn cross_service_trace_captures_each_service() {
    // Each service runs its own recorder, so each sees the failure shape for the first time.
    let (gateway, billing) = (local_store("dedup"), local_store("dedup"));
    let (g, b) = (recorder_over(&gateway), recorder_over(&billing));
    for recorder in [&g, &b] {
        recorder.set_cooldown(Duration::from_secs(60));
        fail_in_trace(recorder, "call", "trace-cascade");
        recorder.flush().await;
        assert_eq!(recorder.stats().captures, 1);
    }
    assert_eq!(gateway.list().await.unwrap().len(), 1);
    assert_eq!(billing.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn failed_write_does_not_start_the_cooldown() {
    // A sink folder that is a file, so every write fails.
    let dir = temp_dir("rec-bad");
    std::fs::write(&dir, b"not a folder").unwrap();
    let store = Arc::new(Store::new(Sink::Local { dir: dir.clone() }, Cipher::generate()));
    let recorder = recorder_over(&store);
    recorder.set_cooldown(Duration::from_secs(60));
    fail(&recorder, "a", 500, None);
    recorder.flush().await;
    fail(&recorder, "b", 500, None);
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.sink_errors, stats.suppressed_duplicates), (2, 0));
    std::fs::remove_file(&dir).unwrap();
}

/// One 2xx request to `target`, with the response when the engine asked for it.
fn ok_request(recorder: &Recorder, id: &str, target: &str, body: &str) -> bool {
    let reply = recorder.start(op(id), request_to(target), TraceLink::default());
    let asked = reply == reproit_record::EngineMsg::Ok { capture_response: true };
    let mut end = outcome(200);
    let headers = vec![("x-api-key".to_owned(), "key-1234567890".to_owned())];
    end.response =
        asked.then(|| HttpResponse { status: 200, headers, body: Body::Text(body.into()) });
    recorder.end(op(id), end, Ticks::default());
    asked
}

#[tokio::test]
async fn sampling_off_asks_for_no_response_and_writes_no_success() {
    let recorder = recorder();
    recorder.set_sample_success(Duration::ZERO);
    assert!(!ok_request(&recorder, "a", "/orders", "{}"));
    recorder.flush().await;
    assert_eq!(recorder.stats().captures, 0);
}

#[tokio::test]
async fn sampling_writes_one_redacted_success_per_route() {
    let store = local_store("dedup");
    let recorder = recorder_over(&store);
    recorder.set_sample_success(Duration::from_secs(60));
    recorder.set_ignore_paths(vec!["/health".to_owned()]);
    let body = r#"{"total":5,"password":"hunter2hunter2","note":"Bearer abcdef1234567890"}"#;
    for i in 0..50 {
        let asked = ok_request(&recorder, &format!("a{i}"), "/orders?page=1", body);
        assert_eq!(asked, i == 0, "only a route without a sample asks for the response");
    }
    assert!(ok_request(&recorder, "b", "/carts", "{}"));
    assert!(!ok_request(&recorder, "h", "/health", "{}"));
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.sampled_success, stats.ops_started), (2, 2, 51));
    let mut kept = Vec::new();
    for id in store.list().await.unwrap() {
        kept.push(store.load(&id).await.unwrap());
    }
    assert!(kept.iter().all(|c| c.kind == Kind::Success));
    let orders = kept.iter().find(|c| c.request.target.starts_with("/orders")).unwrap();
    let json = String::from_utf8(orders.to_json().unwrap()).unwrap();
    let response = orders.outcome.response.as_ref().unwrap();
    assert!(matches!(&response.body, Body::Text(t) if t.contains("\"total\":5")), "{json}");
    for secret in ["hunter2hunter2", "abcdef1234567890", "key-1234567890"] {
        assert!(!json.contains(secret), "{secret} leaked: {json}");
    }
}

/// Routes before and after normalization. A query never splits a route, and a word stays.
const ROUTES: &[(&str, &str)] = &[
    ("/orders/123/items/456", "/orders/:id/items/:id"),
    ("/orders/550e8400-e29b-41d4-a716-446655440000", "/orders/:id"),
    ("/blobs/9f86d081884c7d659a2feaa0c55ad015", "/blobs/:id"),
    ("/sessions/abcdef0123456789xyz", "/sessions/:id"),
    ("/orders?page=2&id=7", "/orders"),
    ("/orders/12?expand=1", "/orders/:id"),
    ("/notifications/preferences", "/notifications/preferences"),
    ("/internationalization/v2", "/internationalization/v2"),
    ("/", "/"),
];

#[test]
fn route_shape_replaces_ids_only() {
    for (target, want) in ROUTES {
        assert_eq!(route_shape(target), *want, "{target}");
    }
}

#[tokio::test]
async fn failure_storm_over_many_ids_writes_one_capture() {
    let recorder = recorder();
    recorder.set_cooldown(Duration::from_secs(60));
    for i in 1..=100 {
        let id = op(&format!("f{i}"));
        recorder.start(id.clone(), request_to(&format!("/orders/{i}")), TraceLink::default());
        recorder.end(id, outcome(500), Ticks::default());
    }
    recorder.flush().await;
    let stats = recorder.stats();
    assert_eq!((stats.captures, stats.suppressed_duplicates), (1, 99));
}

#[tokio::test]
async fn success_sampling_over_many_ids_writes_one_capture() {
    let recorder = recorder();
    recorder.set_sample_success(Duration::from_secs(60));
    for i in 1..=100 {
        ok_request(&recorder, &format!("s{i}"), &format!("/orders/{i}"), "{}");
    }
    recorder.flush().await;
    assert_eq!(recorder.stats().sampled_success, 1);
}
