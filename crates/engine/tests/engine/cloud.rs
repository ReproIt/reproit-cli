use std::path::{Path, PathBuf};
use std::time::Duration;

use reproit_capsule::metadata;
use reproit_engine::{CheckReport, Cipher, Cloud, CloudSink, Redactor, Sink, Store};
use reproit_record::{Capture, CaptureId, ErrorIdentity};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::common::{capture, fail, recorder_over, temp_dir};

#[test]
fn metadata_holds_no_query_header_body_or_secret() {
    let mut c = capture(Vec::new(), Vec::new(), Vec::new());
    c.request.target = "/pay?card=4242424242424242".to_owned();
    c.request.headers.push(("authorization".to_owned(), "Bearer tok_header".to_owned()));
    let message = "charge failed for sk_live_abcdefghijkl".to_owned();
    let frame = Some("pay.js:22".to_owned());
    c.outcome.error = Some(ErrorIdentity { kind: "TypeError".to_owned(), message, frame });
    c.name = Some("pay with sk_live_abcdefghijkl".to_owned());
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
    assert!(meta["name"].as_str().unwrap().starts_with("pay with "), "{text}");
    assert_eq!(meta["kind"], "failure");
    assert_eq!(keys.len(), 12, "only the fields the Cloud API accepts: {keys:?}");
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

/// Regression: a failed upload returned before the quota check, so the cache grew past
/// `max_bytes` while Cloud was down.
#[tokio::test]
async fn failed_uploads_still_keep_the_cache_under_its_quota() {
    let cache = temp_dir("cloud-quota");
    let cloud = Cloud::new("http://127.0.0.1:1", "reproit_live_test".to_owned());
    let sink = Sink::Cloud(CloudSink::new(cloud, cache.clone(), Redactor::new(&[], &[])));
    let one = capture(Vec::new(), Vec::new(), Vec::new());
    let size = Cipher::generate().seal(&one.to_json().unwrap()).len() as u64;
    let store = Store::new(sink, Cipher::generate()).with_max_bytes(size * 3);
    for n in 0..10 {
        let mut c = one.clone();
        c.id = CaptureId::new(1_700_000_000_000 + n, 7);
        assert!(store.save(&c).await.is_err(), "the upload fails");
    }
    let used: u64 =
        std::fs::read_dir(&cache).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
    assert!(used <= size * 3, "{used} bytes in the cache over a quota of {}", size * 3);
    assert!(store.evicted() > 0);
    let _ = std::fs::remove_dir_all(&cache);
}

/// Regression: with Cloud hanging, the 64 uploads held every write slot and later captures were
/// dropped, not even cached on this host.
#[tokio::test]
async fn captures_past_the_upload_queue_stay_in_the_local_cache() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Accept each upload and never answer it.
    let hang = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((conn, _)) = listener.accept().await {
            held.push(conn);
        }
    });
    let cache = temp_dir("cloud-hang");
    let cloud = Cloud::new(&url, "reproit_live_test".to_owned());
    let sink = Sink::Cloud(CloudSink::new(cloud, cache.clone(), Redactor::new(&[], &[])));
    let recorder = recorder_over(&std::sync::Arc::new(Store::new(sink, Cipher::generate())));
    for n in 0..100 {
        fail(&recorder, &format!("op-{n}"), 500, None);
    }
    // Dot names are writes and claims in progress, which the store never lists.
    let cached = || {
        let listed = |e: &std::fs::DirEntry| !e.file_name().to_string_lossy().starts_with('.');
        std::fs::read_dir(&cache).map_or(0, |d| d.filter_map(Result::ok).filter(listed).count())
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while cached() < 100 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(cached(), 100, "every capture is on this host: {:?}", recorder.stats());
    hang.abort();
    let _ = std::fs::remove_dir_all(&cache);
}

/// A Cloud that takes uploads, or answers upload request `n` (from 0) with `refuse(n)`. It sends
/// the request line of every call. `GET /blob` gives the next of `blobs`.
async fn upload_mock(
    refuse: impl Fn(usize) -> Option<u16> + Send + 'static,
) -> (String, mpsc::UnboundedReceiver<String>) {
    cloud_mock(refuse, Vec::new()).await
}

async fn cloud_mock(
    refuse: impl Fn(usize) -> Option<u16> + Send + 'static,
    blobs: Vec<Vec<u8>>,
) -> (String, mpsc::UnboundedReceiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (url, (tx, rx)) = (base.clone(), mpsc::unbounded_channel());
    tokio::spawn(async move {
        let (mut uploads, mut blobs) = (0, blobs.into_iter());
        while let Ok((mut conn, _)) = listener.accept().await {
            let mut buf = Vec::new();
            // The blob of a PUT is not text, so only the head is read as text.
            let line = loop {
                assert!(conn.read_buf(&mut buf).await.unwrap() > 0, "a cut request");
                let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                let head = String::from_utf8_lossy(&buf[..at]).to_lowercase();
                let length = head.lines().find_map(|l| l.strip_prefix("content-length: "));
                if buf.len() >= at + 4 + length.map_or(0, |n| n.parse().unwrap()) {
                    let text = String::from_utf8_lossy(&buf[..at]);
                    break text.lines().next().unwrap().to_owned();
                }
            };
            let mut status = 200;
            if line.contains("/upload-url") || line.starts_with("PATCH") {
                status = refuse(uploads).unwrap_or(200);
                uploads += 1;
            }
            let reply = if line.starts_with("GET /blob") {
                blobs.next().expect("a blob for each download")
            } else {
                format!(r#"{{"url":"{url}/blob"}}"#).into_bytes()
            };
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                reply.len()
            );
            let _ = tx.send(line);
            conn.write_all(&[head.into_bytes(), reply].concat()).await.unwrap();
        }
    });
    (base, rx)
}

fn cloud_store(url: &str, cache: &Path, cipher: &Cipher) -> Store {
    let cloud = Cloud::new(url, "reproit_live_test".to_owned());
    let sink = CloudSink::new(cloud, cache.to_path_buf(), Redactor::new(&[], &[]));
    Store::new(Sink::Cloud(sink), cipher.clone())
}

/// Saves two captures while Cloud is down, one of them past the upload queue.
async fn two_pending(cache: &Path, cipher: &Cipher) -> [Capture; 2] {
    // Nothing listens on port 1, so every Cloud call fails.
    let store = cloud_store("http://127.0.0.1:1", cache, cipher);
    let first = capture(Vec::new(), Vec::new(), Vec::new());
    let mut second = first.clone();
    second.id = CaptureId::new(1_800_000_000_000, 7);
    assert!(store.save(&first).await.is_err(), "the upload fails");
    store.save_cached(&second).await.unwrap();
    [first, second]
}

fn marker(cache: &Path, c: &Capture) -> PathBuf {
    cache.join(format!(".pending-{}", c.id))
}

fn drain(seen: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
    std::iter::from_fn(|| seen.try_recv().ok()).collect()
}

/// Regression: a failed upload was never tried again, so a capture of a Cloud outage stayed on
/// its host for good.
#[tokio::test]
async fn a_failed_upload_goes_once_at_the_next_retry() {
    let (cache, cipher) = (temp_dir("cloud-retry"), Cipher::generate());
    let pending = two_pending(&cache, &cipher).await;
    assert!(pending.iter().all(|c| marker(&cache, c).is_file()));
    let (url, mut seen) = upload_mock(|_| None).await;
    let store = cloud_store(&url, &cache, &cipher);
    assert_eq!(store.retry_uploads().await.unwrap(), 2);
    let one = [
        "POST /v1/captures/upload-url HTTP/1.1",
        "PUT /blob HTTP/1.1",
        "POST /v1/captures HTTP/1.1",
    ];
    assert_eq!(drain(&mut seen), [one, one].concat());
    assert!(!pending.iter().any(|c| marker(&cache, c).exists()));
    assert_eq!(store.retry_uploads().await.unwrap(), 0);
    // A save that uploads at once leaves no marker behind.
    let mut c = pending[0].clone();
    c.id = CaptureId::new(1_800_000_000_001, 7);
    store.save(&c).await.unwrap();
    assert!(!marker(&cache, &c).exists());
    assert_eq!(drain(&mut seen), one, "the second retry sent nothing");
    let _ = std::fs::remove_dir_all(&cache);
}

/// Regression: a retry must not download a blob that the quota evicted, and must not drop one
/// that another key sealed.
#[tokio::test]
async fn a_retry_drops_the_marker_of_an_evicted_blob_only() {
    let (cache, cipher) = (temp_dir("cloud-evicted"), Cipher::generate());
    let [gone, kept] = two_pending(&cache, &cipher).await;
    std::fs::remove_file(cache.join(format!("{}.cap", gone.id))).unwrap();
    let (url, mut seen) = upload_mock(|_| None).await;
    let other_key = cloud_store(&url, &cache, &Cipher::generate());
    assert_eq!(other_key.retry_uploads().await.unwrap(), 0);
    assert!(!marker(&cache, &gone).exists());
    assert!(marker(&cache, &kept).is_file());
    assert!(cache.join(format!("{}.cap", kept.id)).is_file());
    assert_eq!(drain(&mut seen), Vec::<String>::new());
    let _ = std::fs::remove_dir_all(&cache);
}

/// Regression: a retry during an outage must cost one request, while a refusal of one capture
/// must not hold back the others.
#[tokio::test]
async fn a_retry_stops_at_an_outage_and_passes_a_refused_capture() {
    let (cache, cipher) = (temp_dir("cloud-outage"), Cipher::generate());
    let pending = two_pending(&cache, &cipher).await;
    for (status, requests) in [(503, 1), (401, 1), (429, 1), (400, 2), (404, 2), (422, 2)] {
        let (url, mut seen) = upload_mock(move |_| Some(status)).await;
        let got = cloud_store(&url, &cache, &cipher).retry_uploads().await;
        assert_eq!(got.is_err(), requests == 1, "{status}: {got:?}");
        assert_eq!(drain(&mut seen).len(), requests, "{status}");
        assert!(pending.iter().all(|c| marker(&cache, c).is_file()), "{status}");
    }
    let _ = std::fs::remove_dir_all(&cache);
}

/// Regression: Cloud answers 409 for a capture that it has. That gave "no presigned URL", which
/// failed the save and stopped every retry.
#[tokio::test]
async fn a_capture_that_cloud_has_counts_as_uploaded() {
    let (cache, cipher) = (temp_dir("cloud-409"), Cipher::generate());
    let [first, second] = two_pending(&cache, &cipher).await;
    let (url, mut seen) = upload_mock(|n| (n == 0).then_some(409)).await;
    let store = cloud_store(&url, &cache, &cipher);
    assert_eq!(store.retry_uploads().await.unwrap(), 2);
    let ask = "POST /v1/captures/upload-url HTTP/1.1";
    let sent = [ask, ask, "PUT /blob HTTP/1.1", "POST /v1/captures HTTP/1.1"];
    assert_eq!(drain(&mut seen), sent);
    assert!(!marker(&cache, &first).exists() && !marker(&cache, &second).exists());
    let (url, mut seen) = upload_mock(|_| Some(409)).await;
    let store = cloud_store(&url, &cache, &cipher);
    store.save(&first).await.unwrap();
    assert_eq!(drain(&mut seen), [ask], "no PUT and no metadata");
    assert!(!marker(&cache, &first).exists());
    // Elsewhere a 409 is a failure.
    let cloud = Cloud::new(&url, "reproit_live_test".to_owned());
    assert!(cloud.rename(&first.id, Some("x")).await.is_err());
    let _ = std::fs::remove_dir_all(&cache);
}

/// Regression: a download was cached before it was opened, so one bad blob broke that capture
/// until someone cleared the cache.
#[tokio::test]
async fn a_bad_blob_does_not_stay_in_the_cache() {
    let (cache, cipher) = (temp_dir("cloud-bad-blob"), Cipher::generate());
    let c = capture(Vec::new(), Vec::new(), Vec::new());
    let good = cipher.seal(&c.to_json().unwrap());
    let blobs = vec![b"junk".to_vec(), good.clone(), good.clone(), b"junk".to_vec()];
    let (url, mut seen) = cloud_mock(|_| None, blobs).await;
    let store = cloud_store(&url, &cache, &cipher);
    let cached = cache.join(format!("{}.cap", c.id));
    assert!(store.load(&c.id).await.is_err());
    assert!(!cached.exists(), "the bad blob was cached");
    assert_eq!(store.load(&c.id).await.unwrap(), c);
    // A bad blob that is in the cache already is a miss.
    std::fs::write(&cached, b"old junk").unwrap();
    assert_eq!(store.load(&c.id).await.unwrap(), c);
    assert_eq!(std::fs::read(&cached).unwrap(), good);
    drain(&mut seen);
    assert_eq!(store.load(&c.id).await.unwrap(), c);
    assert!(drain(&mut seen).is_empty(), "a good blob needs no network");
    // When Cloud has nothing better, the cached copy stays.
    std::fs::write(&cached, b"other key").unwrap();
    assert!(store.load(&c.id).await.is_err());
    assert_eq!(std::fs::read(&cached).unwrap(), b"other key");
    let _ = std::fs::remove_dir_all(&cache);
}

/// Two failed asserts on one route are two failures. The same assert in two captures, each
/// redacted under its own key, is one failure.
#[test]
fn assertion_reasons_reach_metadata_and_split_the_fingerprint() {
    let redactor = Redactor::new(&[], &[]);
    let assert_failed = |reason: &str| {
        let mut c = capture(Vec::new(), Vec::new(), Vec::new());
        c.request.method = "POST".to_owned();
        c.request.target = "/pay?n=1".to_owned();
        c.outcome = reproit_record::Outcome::new(200, None);
        c.outcome.capture_reason = Some(reason.to_owned());
        c.request.headers.push(("x-api-key".to_owned(), "k-12345678".to_owned()));
        redactor.redact(&mut c);
        metadata(&redactor, &c)
    };
    let (total, stock) = (assert_failed("total mismatch"), assert_failed("stock below zero"));
    assert_eq!(
        (&total["error_kind"], &total["error_message"]),
        (&"assertion".into(), &"total mismatch".into())
    );
    let fingerprint = total["error_fingerprint"].as_str().unwrap();
    assert!(fingerprint.starts_with("assertion:") && fingerprint.ends_with("@POST /pay"));
    assert_ne!(total["error_fingerprint"], stock["error_fingerprint"]);
    let (a, b) = (assert_failed("key k-12345678 refused"), assert_failed("key k-12345678 refused"));
    assert_ne!(a["error_message"], b["error_message"], "each capture has its own key");
    assert_eq!(a["error_fingerprint"], b["error_fingerprint"]);
    let long = assert_failed(&"x".repeat(2_000));
    assert_eq!(long["error_message"].as_str().unwrap().len(), 500);
}

/// The Cloud API takes at most 1,000 results per report, and a trace is found by its ID.
#[tokio::test]
async fn reports_go_in_batches_and_traces_by_id() {
    let (base, mut seen) = crate::notify::mock(false).await;
    let cloud = Cloud::new(&base, "reproit_live_test".to_owned());
    let report = |i| CheckReport { id: format!("f-{i}"), kind: "capture", pass: true };
    let results: Vec<CheckReport> = (0..2_500).map(report).collect();
    cloud.report("c1", "main", &results, false).await.unwrap();
    let mut sizes = Vec::new();
    while let Ok(got) = seen.try_recv() {
        assert_eq!(got.0, "POST /v1/checks/report HTTP/1.1");
        sizes.push(got.2["results"].as_array().unwrap().len());
    }
    assert_eq!(sizes, [1_000, 1_000, 500]);
    // Only a baseline report says so, so that an older Cloud server takes the others.
    for baseline in [true, false] {
        cloud.report("c1", "pr-1", &results[..1], baseline).await.unwrap();
        assert_eq!(seen.recv().await.unwrap().2.get("baseline"), baseline.then_some(&true.into()));
    }
    let trace = reproit_record::TraceId::try_from("t-1".to_owned()).unwrap();
    // The mock answers with no list, which is an error, after it has seen the request.
    assert!(cloud.trace_ids(&trace).await.is_err());
    assert_eq!(seen.recv().await.unwrap().0, "GET /v1/captures?trace_id=t-1 HTTP/1.1");
}

/// Serves one canned JSON reply after `delay` and returns the request head that it saw.
async fn serve_once(
    reply: &'static str,
    delay: Duration,
) -> (String, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = conn.read(&mut buf).await.unwrap();
        tokio::time::sleep(delay).await;
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{reply}", reply.len());
        conn.write_all(head.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    });
    (url, seen)
}

#[tokio::test]
async fn trace_flushes_sends_the_key_and_keeps_only_valid_ids() {
    let reply = r#"{"now_ms":1700000000123,"trace_ids":["t-1","bad id","x/y","t_2",7,""]}"#;
    let (url, seen) = serve_once(reply, Duration::ZERO).await;
    let cloud = Cloud::new(&url, "reproit_live_test".to_owned());
    let (now, ids) = cloud.trace_flushes(1_699_999_999_000, Duration::from_secs(25)).await.unwrap();
    assert_eq!(now, 1_700_000_000_123);
    let ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
    assert_eq!(ids, ["t-1", "t_2"]);
    let head = seen.await.unwrap();
    let want = "GET /v1/traces/flushes?since_ms=1699999999000&wait_ms=25000 ";
    assert!(head.starts_with(want), "{head}");
    assert!(head.to_lowercase().contains("authorization: bearer reproit_live_test"), "{head}");
}

#[tokio::test]
async fn baseline_asks_for_the_service_and_keeps_only_capture_ids() {
    let reply = r#"[{"id":"f-1797166492921-18bb0d50"},{"id":"bad id"},{"id":7}]"#;
    let (url, seen) = serve_once(reply, Duration::ZERO).await;
    let cloud = Cloud::new(&url, "reproit_live_test".to_owned());
    let ids = cloud.baseline(Some("shop-api"), 50).await.unwrap();
    assert_eq!(
        ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["f-1797166492921-18bb0d50"]
    );
    let head = seen.await.unwrap();
    assert!(head.starts_with("GET /v1/captures/baseline?limit=50&service=shop-api "), "{head}");
    // A name that would change the query is refused before any request.
    assert!(cloud.baseline(Some("a&kept=true"), 50).await.is_err());
}

#[tokio::test]
async fn trace_flushes_rejects_a_reply_without_now_ms() {
    let (url, _seen) = serve_once(r#"{"trace_ids":["t1"]}"#, Duration::ZERO).await;
    let cloud = Cloud::new(&url, "reproit_live_test".to_owned());
    assert!(cloud.trace_flushes(0, Duration::ZERO).await.is_err());
}

/// Cloud holds a flush poll for its wait, so the request may outlast the wait. An empty reply at
/// the end of the wait is no error, and a held reply comes back the moment Cloud sends it.
#[tokio::test]
async fn a_flush_poll_outlasts_its_wait_and_takes_an_empty_reply() {
    let (url, seen) =
        serve_once(r#"{"now_ms":7,"trace_ids":[]}"#, Duration::from_millis(600)).await;
    let cloud = Cloud::new(&url, "reproit_live_test".to_owned());
    let start = std::time::Instant::now();
    let (now, ids) = cloud.trace_flushes(0, Duration::from_millis(100)).await.unwrap();
    assert_eq!((now, ids.len()), (7, 0));
    assert!(start.elapsed() < Duration::from_secs(2), "the reply ends the poll");
    assert!(seen.await.unwrap().contains("wait_ms=100 "));
}
