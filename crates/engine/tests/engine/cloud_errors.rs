//! What a refused or unreachable Cloud call says.

use reproit_engine::{CheckReport, Cipher, Cloud, CloudSink, Redactor, Sink, Store};
use reproit_record::{CaptureId, TraceId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::{capture, temp_dir};

/// A Cloud that answers every request with `status` and `body`. Returns its base URL.
async fn fake_cloud(status: u16, body: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            // The requests of these tests are small: one read takes the head.
            let _ = conn.read(&mut [0; 16 * 1024]).await;
            let size = body.len();
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {size}\r\nconnection: close\r\n\r\n{body}"
            );
            let _ = conn.write_all(reply.as_bytes()).await;
        }
    });
    url
}

fn store(url: &str) -> Store {
    let cloud = Cloud::new(url, "reproit_live_test".to_owned());
    let cache = temp_dir("cloud-errors");
    let sink = Sink::Cloud(CloudSink::new(cloud, cache, Redactor::new(&[], &[])));
    Store::new(sink, Cipher::generate())
}

/// The error of an upload, a list, a delete, and a check report.
async fn errors(url: &str) -> [String; 4] {
    let (store, cloud) = (store(url), Cloud::new(url, "reproit_live_test".to_owned()));
    let c = capture(vec![], vec![], vec![]);
    let report = [CheckReport { id: c.id.to_string(), kind: "capture", pass: true }];
    [
        store.save(&c).await.unwrap_err().to_string(),
        store.list().await.unwrap_err().to_string(),
        store.remove(&c.id).await.unwrap_err().to_string(),
        cloud.report("c", "b", &report, false).await.unwrap_err().to_string(),
    ]
}

#[tokio::test]
async fn a_401_and_402_give_the_page_to_fix_them() {
    let url = fake_cloud(401, r#"{"error":"invalid or missing API key"}"#).await;
    let want = format!(
        "REPROIT_API_KEY is invalid or revoked (401). Create a new key at {url}/app/settings."
    );
    assert_eq!(errors(&url).await, [&want; 4].map(String::clone));
    let url = fake_cloud(402, r#"{"error":"needs a Team subscription"}"#).await;
    let [upload, list, ..] = errors(&url).await;
    let subscribe = format!("Subscribe at {url}/app/settings.");
    let want = "this org has no Team subscription (402), so captures are not uploaded.";
    assert_eq!(upload, format!("{want} {subscribe}"));
    let want = "this org has no Team subscription (402), so Cloud refuses this call.";
    assert_eq!(list, format!("{want} {subscribe}"));
}

#[tokio::test]
async fn a_403_names_the_key_that_can_do_the_call() {
    let ci = r#"{"error":"the ci scope of this API key does not allow this request"}"#;
    let [upload, _, delete, _] = errors(&fake_cloud(403, ci).await).await;
    assert_eq!(upload, "a ci key cannot upload captures (403). Use an ingest key in production.");
    let other = "the ci key scope does not allow this call (403). Use an admin key.";
    assert_eq!(delete, other);
    let ingest = r#"{"error":"the ingest scope of this API key does not allow this request"}"#;
    let [_, list, _, report] = errors(&fake_cloud(403, ingest).await).await;
    assert_eq!(list, "an ingest key cannot read captures (403). Use a ci key in CI.");
    assert_eq!(report, "an ingest key cannot report check results (403). Use a ci key in CI.");
    // A firewall in front of Cloud also sends 403, and that is not about the key.
    let [upload, ..] = errors(&fake_cloud(403, "error code: 1010").await).await;
    assert!(upload.ends_with("status 403: error code: 1010"), "{upload}");
}

#[tokio::test]
async fn a_404_points_at_the_url_and_a_missing_capture_stays_named() {
    let url = fake_cloud(404, "").await;
    let cloud = Cloud::new(&url, "reproit_live_test".to_owned());
    let trace = TraceId::try_from("t-x".to_owned()).unwrap();
    let err = cloud.trace_ids(&trace).await.unwrap_err().to_string();
    assert_eq!(err, "Cloud has no /v1/captures?trace_id=t-x (404). Check [sink] cloud_url.");
    let id = CaptureId::new(1_700_000_000_000, 7);
    let want = format!("capture {id} not found");
    assert_eq!(cloud.rename(&id, None).await.unwrap_err().to_string(), want);
    assert_eq!(store(&url).load(&id).await.unwrap_err().to_string(), want);
    assert_eq!(store(&url).remove(&id).await.unwrap_err().to_string(), want);
}

#[tokio::test]
async fn an_unreachable_cloud_gives_the_host_and_the_cause() {
    // Nothing listens on port 1.
    let cloud = Cloud::new("http://user:secret@127.0.0.1:1", "reproit_live_test".to_owned());
    let id = CaptureId::new(1_700_000_000_000, 7);
    let err = cloud.rename(&id, None).await.unwrap_err().to_string();
    assert!(err.starts_with("cannot reach 127.0.0.1:1: "), "{err}");
    assert!(err.ends_with(". Check the network and [sink] cloud_url."), "{err}");
    assert!(err.to_lowercase().contains("refused"), "{err}");
    assert!(!err.contains("secret") && !err.contains("v1/captures"), "{err}");
}
