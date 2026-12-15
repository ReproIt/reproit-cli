use std::process::Command;
use std::time::Duration;

use reproit_engine::{
    Cipher, EngineError, S3Config, S3Sink, SigningInput, Sink, Store, sigv4_authorization,
};

use crate::common::{capture, redis};

type Pair = (String, String);

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// AWS Signature Version 4 test suite vectors (`get-vanilla`, `get-vanilla-query-order-key-case`).
#[test]
fn sigv4_matches_the_aws_test_suite() {
    let query =
        [("Param2".to_owned(), "value2".to_owned()), ("Param1".to_owned(), "value1".to_owned())];
    let cases: [(&str, &[Pair], &str); 2] = [
        ("get-vanilla", &[], "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"),
        (
            "get-vanilla-query-order-key-case",
            &query,
            "b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500",
        ),
    ];
    let headers = [
        ("Host".to_owned(), "example.amazonaws.com".to_owned()),
        ("X-Amz-Date".to_owned(), "20150830T123600Z".to_owned()),
    ];
    for (name, query, signature) in cases {
        let got = sigv4_authorization(&SigningInput {
            method: "GET",
            path: "/",
            query,
            headers: &headers,
            payload_sha256: EMPTY_SHA256,
            amz_date: "20150830T123600Z",
            region: "us-east-1",
            service: "service",
            access_key_id: "AKIDEXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        });
        let want = format!(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, Signature={signature}"
        );
        assert_eq!(got, want, "{name}");
    }
}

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
    let names = ["a.cap", "b.cap", "c.txt"];
    for name in names {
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

    let mut wrong = base("bkt");
    wrong.secret_access_key = "wrong".to_owned();
    let denied = Sink::S3(S3Sink::new(wrong)).get("b.cap").await;
    assert!(matches!(denied, Err(EngineError::S3 { status: 403, .. })), "{denied:?}");
    // A missing bucket is a storage error that names the bucket, never a missing capture.
    let err = Sink::S3(S3Sink::new(base("nobkt"))).get("b.cap").await.unwrap_err().to_string();
    assert_eq!(err, "S3 request failed with status 404: bucket nobkt: NoSuchBucket");
}
