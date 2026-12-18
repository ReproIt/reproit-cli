//! The S3 sink and store against a real `MinIO` server in a Linux Docker container.

use std::process::Command;
use std::time::Duration;

use reproit_engine::{Cipher, EngineError, S3Config, S3Sink, Sink, Store};

use crate::common::{capture, redis};

fn docker(args: &[&str]) -> Option<String> {
    let out = Command::new("docker").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Stops the container even when an assertion fails.
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
    }
}

#[tokio::test]
async fn s3_sink_and_store_against_minio() {
    if Command::new("docker").arg("--version").output().is_err() {
        println!("skipped: docker is not on PATH");
        return;
    }
    let run = "run -d --rm -p 127.0.0.1::9000 -e MINIO_ROOT_USER=reproit \
               -e MINIO_ROOT_PASSWORD=reproit-secret \
               pgsty/minio:RELEASE.2026-08-04T00-00-00Z server /data";
    let run: Vec<&str> = run.split_whitespace().collect();
    let container = Container(docker(&run).expect("docker run minio"));
    let port = docker(&["port", &container.0, "9000"]).expect("docker port");
    let endpoint = format!("http://{}", port.lines().next().unwrap());
    let base = |bucket: &str| S3Config {
        endpoint: endpoint.clone(),
        bucket: bucket.to_owned(),
        region: "us-east-1".to_owned(),
        prefix: "captures/".to_owned(),
        access_key_id: "reproit".to_owned(),
        secret_access_key: "reproit-secret".to_owned(),
        session_token: None,
    };
    // `mc` is in the image: make the bucket once the server answers.
    let mb = "mc alias set local http://127.0.0.1:9000 reproit reproit-secret && mc mb local/bkt";
    let mut ready = false;
    for _ in 0..100 {
        if docker(&["exec", &container.0, "sh", "-c", mb]).is_some() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(ready, "minio did not start");

    let sink = Sink::S3(S3Sink::new(base("bkt")));
    for name in ["a.cap", "b.cap", "c.txt"] {
        sink.put(name, name.as_bytes().to_vec()).await.unwrap();
    }
    assert_eq!(sink.list("cap").await.unwrap(), ["a.cap", "b.cap"]);
    assert_eq!(sink.get("b.cap").await.unwrap(), b"b.cap");
    sink.delete("a.cap").await.unwrap();
    assert!(matches!(sink.get("a.cap").await, Err(EngineError::NotFound(_))));

    let store = Store::new(Sink::S3(S3Sink::new(base("bkt"))), Cipher::generate());
    let cap = capture(vec![redis(&["GET", "k"], "v")], vec![], vec![]);
    store.save(&cap).await.unwrap();
    assert_eq!(store.load(&cap.id).await.unwrap(), cap);
    assert!(store.list().await.unwrap().contains(&cap.id));

    let wrong = S3Config { secret_access_key: "wrong".to_owned(), ..base("bkt") };
    let denied = Sink::S3(S3Sink::new(wrong)).get("b.cap").await;
    assert!(matches!(denied, Err(EngineError::S3 { status: 403, .. })), "{denied:?}");
    // A missing bucket is a storage error that names the bucket, never a missing capture.
    let err = Sink::S3(S3Sink::new(base("nobkt"))).get("b.cap").await.unwrap_err().to_string();
    assert_eq!(err, "S3 request failed with status 404: bucket nobkt: NoSuchBucket");
}
