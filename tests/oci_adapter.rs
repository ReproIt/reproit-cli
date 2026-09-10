mod support;

use std::{fs, net::TcpListener, str::FromStr};

use reproit_core::{
    identity::{Digest, FuzzCampaignId},
    model::{FuzzAction, FuzzCasePlan, FuzzCasePlanFormat, fuzz_plan_digest},
};
use reproit_fuzzer::{
    adapter::TargetAdapter,
    adapters::{
        campaign::CampaignAdapter,
        http::{HttpRequest, send},
    },
    campaign::CampaignFile,
    case_plan::CaseStore,
};

#[test]
#[allow(clippy::too_many_lines)]
fn oci_adapter_runs_an_immutable_image_and_cleans_up() {
    let Ok(image) = std::env::var("REPROIT_TEST_OCI_IMAGE") else {
        eprintln!("OCI conformance skipped because REPROIT_TEST_OCI_IMAGE is not set");
        return;
    };
    let listener = TcpListener::bind("[::1]:0").expect("ephemeral port");
    let port = listener.local_addr().expect("local address").port();
    drop(listener);
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir(workspace.path().join("seed")).expect("seed World");
    fs::write(workspace.path().join("seed/index.html"), b"seed World").expect("seed World file");

    let campaign_text = support::container_campaign_text("oci", port)
        .replace("max_case_seconds = 5", "max_case_seconds = 20")
        .replace(
            &format!("listen = \"127.0.0.1:{port}\""),
            &format!("listen = \"[::1]:{port}\""),
        )
        .replace(
            "registry.example/reproit/service@sha256:\
             0000000000000000000000000000000000000000000000000000000000000000",
            &image,
        )
        .replace(
            "arguments = [\"127.0.0.1:",
            "arguments = [\"python3\", \"-m\", \"http.server\", \"8080\", \
             \"--bind\", \"0.0.0.0\", \"--directory\", \"/reproit/world\"] # ",
        )
        .replace("status = 500", "status = 200");
    let campaign = CampaignFile::parse(&campaign_text).expect("OCI campaign");
    assert_eq!(
        campaign.target.services[0].arguments,
        [
            "python3",
            "-m",
            "http.server",
            "8080",
            "--bind",
            "0.0.0.0",
            "--directory",
            "/reproit/world"
        ]
    );
    assert_eq!(
        campaign.target.services[0].image.as_deref(),
        Some(image.as_str())
    );
    let campaign_id = FuzzCampaignId::from_str(support::CAMPAIGN_ID).expect("campaign ID");
    let prepared = campaign
        .prepare(workspace.path(), campaign_id)
        .expect("prepared campaign");
    let corpus = CaseStore::load(workspace.path(), &campaign).expect("case store");
    let body_digest = Digest::of(&[]);
    let mut adapter =
        CampaignAdapter::new(workspace.path(), campaign, corpus, campaign_id).expect("OCI adapter");
    let mut plan = FuzzCasePlan {
        actions: vec![FuzzAction::SendHttp {
            body_digest,
            method: "GET".to_owned(),
            path: "/".to_owned(),
            sequence: 0,
            target: "orders".to_owned(),
        }],
        algorithm_version: 1,
        campaign_id,
        case_id: support::case_id(),
        format: FuzzCasePlanFormat::V1,
        plan_digest: Digest::of(b"pending"),
        seed: 1,
        world_digest: prepared.contract.seed_world_digest,
    };
    plan.plan_digest = fuzz_plan_digest(&plan).expect("plan digest");

    adapter
        .validate(&prepared.contract)
        .expect("adapter validation");
    let mut case = adapter
        .restore_seed(&prepared.contract)
        .expect("restored OCI case");
    adapter.start(&mut case).expect("started OCI case");
    let response = send(
        &HttpRequest {
            address: format!("[::1]:{port}").parse().expect("control address"),
            body: &[],
            context: None,
            host: "orders",
            method: "GET",
            parent_operation: None,
            path: "/",
            partial_bytes: None,
            timeout: std::time::Duration::from_secs(2),
        },
        1_024,
    )
    .expect("seed World response");
    assert_eq!(response.body, b"seed World");
    let action_result = adapter.apply(&mut case, &plan.actions[0]);
    let signals = action_result.and_then(|()| adapter.observe(&mut case));
    adapter.cleanup(case).expect("OCI cleanup");
    let signals = signals.expect("OCI action and observation");
    assert!(matches!(
        signals.as_slice(),
        [reproit_core::model::FuzzSignal::HttpStatus { status: 200, .. }]
    ));
}
