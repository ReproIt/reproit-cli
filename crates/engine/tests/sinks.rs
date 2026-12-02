//! Each sink kind stores, gets, lists, and deletes captures. The `dir` sink
//! always runs. The others need an emulator: `examples/sinks-test.sh`
//! starts them and sets the variables that enable each test.

use std::time::{SystemTime, UNIX_EPOCH};

use reproit_engine::sink::Store;
use reproit_record::config::{Sink, SinkKind};

fn round_trip(store: &Store) {
    let a = format!("captures/{}.json", "a".repeat(8));
    store.put(&a, b"{\"n\":1}").unwrap();
    store.put("captures/b.json", b"{\"n\":2}").unwrap();
    store.put("triage/x.json", b"{}").unwrap();
    assert_eq!(store.get(&a).unwrap().as_deref(), Some(&b"{\"n\":1}"[..]));
    assert_eq!(store.get("captures/none.json").unwrap(), None);
    assert_eq!(
        store.list("captures/").unwrap(),
        [a.clone(), "captures/b.json".into()]
    );
    for key in [a.as_str(), "captures/b.json", "triage/x.json"] {
        store.delete(key).unwrap();
    }
    assert_eq!(store.get(&a).unwrap(), None);
    assert_eq!(store.list("captures/").unwrap(), Vec::<String>::new());
    let checked = store.check();
    let failed: Vec<_> = checked
        .iter()
        .filter(|(_, result)| result.is_err())
        .collect();
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(
        checked.iter().map(|(step, _)| *step).collect::<Vec<_>>(),
        ["write", "read", "list", "delete"]
    );
}

fn sink(kind: SinkKind, url: String, endpoint: Option<String>) -> Sink {
    Sink {
        kind,
        url,
        endpoint,
        region: None,
        retention_days: None,
        public_key: None,
    }
}

/// A new prefix for each run, so runs do not share objects.
fn run_prefix() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    format!("test-{}", nanos.as_nanos())
}

/// The emulator endpoint, or `None` after it prints why the test is skipped.
fn emulator(variable: &str) -> Option<String> {
    let value = std::env::var(variable).ok().filter(|v| !v.is_empty());
    if value.is_none() {
        eprintln!(
            "skipped: {variable} is not set. Run examples/sinks-test.sh to start the emulator."
        );
    }
    value
}

#[test]
fn dir_sink_round_trips() {
    let root = tempfile::tempdir().unwrap();
    let relative = sink(SinkKind::Dir, "shared/captures".into(), None);
    round_trip(&Store::open(Some(&relative), root.path()).unwrap());
    assert!(root.path().join("shared/captures/captures").is_dir());
    let url = format!("dir://{}", root.path().join("abs").display());
    let absolute = sink(SinkKind::Dir, url, None);
    round_trip(&Store::open(Some(&absolute), std::path::Path::new("/unused")).unwrap());
}

#[test]
fn s3_sink_round_trips_on_minio() {
    let Some(endpoint) = emulator("REPROIT_TEST_S3_ENDPOINT") else {
        return;
    };
    let url = format!("s3://captures/{}", run_prefix());
    let store = Store::open(Some(&sink(SinkKind::S3, url, Some(endpoint))), "/".as_ref());
    round_trip(&store.unwrap());
}

/// The S3 sink without `[sink] endpoint` reaches `MinIO` through
/// `AWS_ENDPOINT_URL_S3` or `AWS_ENDPOINT_URL`, and a wrong secret gives an
/// error that names the target. Each case runs in a child process, because
/// a test cannot safely set the environment of its own process.
#[test]
fn s3_sink_takes_the_endpoint_from_the_environment() {
    const NAME: &str = "s3_sink_takes_the_endpoint_from_the_environment";
    let Some(endpoint) = emulator("REPROIT_TEST_S3_ENDPOINT") else {
        return;
    };
    let url = format!("s3://captures/{}", run_prefix());
    let open = || Store::open(Some(&sink(SinkKind::S3, url.clone(), None)), "/".as_ref());
    match std::env::var("REPROIT_TEST_CHILD").as_deref() {
        Ok("works") => return round_trip(&open().unwrap()),
        Ok("denied") => {
            let error = open()
                .unwrap()
                .put("captures/a.json", b"{}")
                .unwrap_err()
                .to_string();
            let target = format!("S3 PUT {endpoint}/captures/test-");
            let hint =
                ": 403 SignatureDoesNotMatch. Check the access key and secret for this host.";
            assert!(
                error.starts_with(&target) && error.ends_with(hint),
                "{error}"
            );
            return eprintln!("{error}");
        }
        _ => {}
    }
    let cases = [
        ("AWS_ENDPOINT_URL_S3", "works", None),
        ("AWS_ENDPOINT_URL", "works", None),
        ("AWS_ENDPOINT_URL_S3", "denied", Some("wrong-secret")),
    ];
    for (variable, outcome, secret) in cases {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", NAME, "--nocapture"])
            .env("REPROIT_TEST_CHILD", outcome);
        child
            .env_remove("AWS_ENDPOINT_URL_S3")
            .env_remove("AWS_ENDPOINT_URL");
        child.env(variable, &endpoint);
        if let Some(secret) = secret {
            child.env("AWS_SECRET_ACCESS_KEY", secret);
        }
        assert!(child.status().unwrap().success(), "{variable} {outcome}");
    }
}

#[test]
fn gcs_sink_round_trips_on_fake_gcs_server() {
    let Some(endpoint) = emulator("REPROIT_TEST_GCS_ENDPOINT") else {
        return;
    };
    let url = format!("gs://captures/{}", run_prefix());
    let store = Store::open(
        Some(&sink(SinkKind::Gcs, url, Some(endpoint))),
        "/".as_ref(),
    );
    round_trip(&store.unwrap());
}

#[test]
fn azure_sink_round_trips_on_azurite() {
    let Some(endpoint) = emulator("REPROIT_TEST_AZURE_ENDPOINT") else {
        return;
    };
    let url = format!("azure://devstoreaccount1/captures/{}", run_prefix());
    let store = Store::open(
        Some(&sink(SinkKind::Azure, url, Some(endpoint))),
        "/".as_ref(),
    );
    round_trip(&store.unwrap());
}
