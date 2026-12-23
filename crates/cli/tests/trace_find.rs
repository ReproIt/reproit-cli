//! `trace::find` with services that share one capture key and one sink.

use std::path::Path;

use reproit_cli::system::ServiceSpec;
use reproit_cli::trace::find;
use reproit_record::{CaptureId, TraceId};

mod common;

const SHARED_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// A project folder whose key is the shared one and whose sink is the folder `shared`.
fn service(root: &Path, name: &str) -> ServiceSpec {
    let path = root.join(name);
    std::fs::create_dir_all(path.join(".reproit")).unwrap();
    std::fs::write(path.join(".reproit/local.key"), SHARED_KEY).unwrap();
    std::fs::write(path.join(".reproit/config.toml"), "[sink]\npath = \"../shared\"\n").unwrap();
    ServiceSpec { name: name.into(), path, command: vec![] }
}

/// Services with one key and one sink list each other's captures. Each must take only its own,
/// or the trace fails with "has 2 captures in this trace".
#[tokio::test]
async fn shared_key_and_sink_give_each_service_only_its_own_capture() {
    let tmp = tempfile::tempdir().unwrap();
    let specs = [service(tmp.path(), "checkout-api"), service(tmp.path(), "billing")];
    for (seq, spec) in (1..).zip(&specs) {
        let mut capture = common::failed_capture(1_797_166_490_000, Some("t-shared"));
        capture.id = CaptureId::new(1_797_166_490_000, seq);
        capture.service = Some(spec.name.clone());
        spec.open().unwrap().store.save(&capture).await.unwrap();
    }
    let trace = TraceId::try_from("t-shared".to_owned()).unwrap();
    let members = find(&specs, &trace).await.unwrap();
    let got: Vec<_> = members.iter().map(|m| (&m.name, m.capture.service.as_ref())).collect();
    assert_eq!(
        got,
        [
            (&"checkout-api".to_owned(), Some(&"checkout-api".to_owned())),
            (&"billing".to_owned(), Some(&"billing".to_owned()))
        ]
    );
}
