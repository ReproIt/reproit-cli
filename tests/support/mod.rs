#![allow(dead_code)]

use std::{fs, str::FromStr};

use reproit_core::identity::{FuzzCampaignId, FuzzCaseId};
use reproit_fuzzer::campaign::CampaignFile;

pub const CAMPAIGN_ID: &str = "fc_01890f3e-7b1c-7cc0-8a1b-123456789abc";
pub const CASE_ID: &str = "case_01890f3e-7b1d-7cc0-8a1b-123456789abc";

pub fn campaign_text(program: &str, port: u16) -> String {
    format!(
        r#"format = "reproit.fuzz-campaign.v1"
name = "checkout-distributed"
project_id = "prj_01890f3e-7b1e-7cc0-8a1b-123456789abc"
service_id = "svc_01890f3e-7b1f-7cc0-8a1b-123456789abc"
adapter = "native-process"

[limits]
max_cases = 10
max_case_seconds = 5
max_concurrency = 2
max_actions_per_case = 10
max_actions_per_second = 50
max_payload_bytes = 65536
max_total_bytes = 1048576
max_processes = 3
max_output_bytes = 1048576
max_fault_duration_ms = 1000
max_restarts = 3

[target]
seed_world = "seed"

[[target.service]]
name = "orders"
program = "{program}"
arguments = ["127.0.0.1:{port}"]
listen = "127.0.0.1:{port}"

[[workload]]
kind = "http"
target = "orders"
method = "POST"
path = "/checkout"

[[fault_policy]]
kind = "http-delay"
target = "orders"
maximum_ms = 50

[[oracle]]
kind = "http-status"
status = 500
"#
    )
}

pub fn queue_campaign_text(program: &str, port: u16) -> String {
    campaign_text(program, port)
        .replace(
            "[[workload]]\nkind = \"http\"\ntarget = \"orders\"\nmethod = \"POST\"\npath = \"/checkout\"",
            "[[workload]]\nkind = \"queue\"\ntarget = \"orders\"\nqueue = \"payments\"",
        )
        .replace(
            "[[fault_policy]]\nkind = \"http-delay\"\ntarget = \"orders\"\nmaximum_ms = 50",
            "[[fault_policy]]\nkind = \"queue-duplicate\"\ntarget = \"orders\"\n\
             queue = \"payments\"\nmaximum_count = 3",
        )
}

pub fn container_campaign_text(adapter: &str, port: u16) -> String {
    let digest = "0".repeat(64);
    let adapter_target = match adapter {
        "kubernetes" => "kubernetes_namespace = \"reproit-case\"",
        "oci" => "oci_runtime = \"docker\"",
        _ => panic!("unsupported test adapter"),
    };
    campaign_text("bin/service", port)
        .replace("adapter = \"native-process\"", &format!("adapter = \"{adapter}\""))
        .replace(
            "seed_world = \"seed\"",
            &format!("seed_world = \"seed\"\n{adapter_target}"),
        )
        .replace(
            "program = \"bin/service\"",
            &format!(
                "image = \"registry.example/reproit/service@sha256:{digest}\"\ncontainer_port = 8080"
            ),
        )
}

pub fn prepared(program: &str, port: u16) -> reproit_fuzzer::campaign::PreparedCampaign {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir(workspace.path().join("seed")).expect("seed World");
    CampaignFile::parse(&campaign_text(program, port))
        .expect("campaign")
        .prepare(
            workspace.path(),
            FuzzCampaignId::from_str(CAMPAIGN_ID).expect("campaign ID"),
        )
        .expect("prepared campaign")
}

pub fn case_id() -> FuzzCaseId {
    FuzzCaseId::from_str(CASE_ID).expect("case ID")
}
