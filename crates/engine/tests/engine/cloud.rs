use reproit_engine::{Cipher, Cloud, CloudSink, Redactor, Sink, Store, metadata};
use reproit_record::ErrorIdentity;

use crate::common::{capture, temp_dir};

#[test]
fn metadata_holds_no_query_header_body_or_secret() {
    let mut c = capture(Vec::new(), Vec::new(), Vec::new());
    c.request.target = "/pay?card=4242424242424242".to_owned();
    c.request.headers.push(("authorization".to_owned(), "Bearer tok_header".to_owned()));
    let message = "charge failed for sk_live_abcdefghijkl".to_owned();
    let frame = Some("pay.js:22".to_owned());
    c.outcome.error = Some(ErrorIdentity { kind: "TypeError".to_owned(), message, frame });
    let meta = metadata(&Redactor::new(&[], &[]), &c);
    let text = meta.to_string();
    for secret in ["4242", "tok_header", "sk_live_abcdefghijkl", "authorization", "op1"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    assert_eq!(meta["route"], "GET /pay");
    assert_eq!(meta["error_fingerprint"], "TypeError@pay.js:22");
    assert_eq!(meta["status"], "failed");
    assert_eq!((&meta["http_status"], &meta["origin"]), (&500.into(), &"recorded".into()));
    let keys: Vec<&String> = meta.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 10, "only the fields the Cloud API accepts: {keys:?}");
}

#[tokio::test]
async fn cloud_sink_fails_open_into_the_local_cache() {
    let cache = temp_dir("cloud");
    // Nothing listens on port 1, so every Cloud call fails.
    let cloud = Cloud::new("http://127.0.0.1:1", "reproit_live_test".to_owned());
    let sink = Sink::Cloud(CloudSink::new(cloud, cache.clone(), Redactor::new(&[], &[])));
    let store = Store::new(sink, Cipher::generate());
    let c = capture(Vec::new(), Vec::new(), Vec::new());
    assert!(store.save(&c).await.is_err(), "the upload fails");
    assert_eq!(store.load(&c.id).await.unwrap(), c, "the capture stays in the cache");
    assert!(store.list().await.is_err(), "the list comes only from Cloud");
    assert!(store.remove(&c.id).await.is_err(), "Cloud cannot be reached");
    assert_eq!(store.load(&c.id).await.unwrap(), c, "so the cached copy stays");
    let _ = std::fs::remove_dir_all(&cache);
}
