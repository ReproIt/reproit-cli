mod support;

use std::fs;

use reproit_fuzzer::{
    adapters::campaign::CampaignAdapter, campaign::CampaignFile, case_plan::CaseStore,
    search::SearchEngine,
};

#[test]
fn valid_campaign_parses_with_all_bounds() {
    let campaign = CampaignFile::parse(&support::campaign_text("bin/service", 18_080))
        .expect("valid campaign");
    assert_eq!(campaign.target.services.len(), 1);
    assert_eq!(campaign.limits.max_processes, 3);
}

#[test]
fn unknown_fields_negative_limits_and_unsupported_actions_fail() {
    let base = support::campaign_text("bin/service", 18_080);
    for invalid in [
        base.replace(
            "adapter = \"native-process\"",
            "adapter = \"native-process\"\nunknown = true",
        ),
        base.replace("max_cases = 10", "max_cases = -1"),
        base.replace("kind = \"http-delay\"", "kind = \"system-call\""),
    ] {
        assert!(CampaignFile::parse(&invalid).is_err());
    }
}

#[test]
fn external_search_engine_config_is_scoped_to_a_relative_harness() {
    let text = format!(
        "{}\n[search]\nengine = \"afl-plus-plus\"\nprogram = \"bin/fuzz-target\"\n\n",
        support::campaign_text("bin/service", 18_080)
    );
    let campaign = CampaignFile::parse(&text).expect("external search campaign");
    assert_eq!(campaign.search.engine, SearchEngine::AflPlusPlus);
    assert_eq!(
        campaign.search.program.as_deref(),
        Some(std::path::Path::new("bin/fuzz-target"))
    );

    let invalid = text.replace("bin/fuzz-target", "../fuzz-target");
    assert!(CampaignFile::parse(&invalid).is_err());
}

#[test]
fn new_lightweight_faults_require_allowlisted_targets() {
    for kind in [
        "http-reset",
        "http-partial",
        "http-truncate",
        "http-timeout",
    ] {
        let replacement = match kind {
            "http-partial" => "kind = \"http-partial\"\ntarget = \"orders\"\nmaximum_bytes = 32",
            "http-truncate" => "kind = \"http-truncate\"\ntarget = \"orders\"\nmaximum_bytes = 32",
            "http-timeout" => "kind = \"http-timeout\"\ntarget = \"orders\"\nmaximum_ms = 32",
            _ => "kind = \"http-reset\"\ntarget = \"orders\"",
        };
        let text = support::campaign_text("bin/service", 18_080).replace(
            "kind = \"http-delay\"\ntarget = \"orders\"\nmaximum_ms = 50",
            replacement,
        );
        CampaignFile::parse(&text).expect("valid lightweight fault");
        let invalid = text.replace("target = \"orders\"", "target = \"unknown\"");
        assert!(CampaignFile::parse(&invalid).is_err());
    }
}

#[test]
fn paths_shells_and_non_loopback_targets_fail() {
    for (program, address) in [
        ("/bin/service", "127.0.0.1:18080"),
        ("bin/../service", "127.0.0.1:18080"),
        ("sh", "127.0.0.1:18080"),
        ("bin/service", "192.0.2.10:18080"),
    ] {
        let text = support::campaign_text(program, 18_080).replace("127.0.0.1:18080", address);
        assert!(CampaignFile::parse(&text).is_err(), "{program} {address}");
    }
}

#[test]
fn production_requires_separate_authorization() {
    let text = support::campaign_text("bin/service", 18_080).replace(
        "adapter = \"native-process\"",
        "adapter = \"native-process\"\ntarget_environment = \"production\"",
    );
    let campaign = CampaignFile::parse(&text).expect("valid production structure");
    assert!(campaign.require_production_authorization(false).is_err());
    campaign
        .require_production_authorization(true)
        .expect("authorized production target");
}

#[test]
fn immutable_oci_and_kubernetes_campaigns_parse() {
    for adapter in ["oci", "kubernetes"] {
        CampaignFile::parse(&support::container_campaign_text(adapter, 18_080))
            .expect("valid container campaign");
    }
}

#[test]
fn container_campaigns_reject_mutable_images_and_unsupported_pause() {
    let mutable = support::container_campaign_text("oci", 18_080).replace(
        "registry.example/reproit/service@sha256:\
         0000000000000000000000000000000000000000000000000000000000000000",
        "registry.example/reproit/service:latest",
    );
    assert!(CampaignFile::parse(&mutable).is_err());

    let pause = support::container_campaign_text("kubernetes", 18_080)
        .replace("kind = \"http-delay\"", "kind = \"process-pause\"");
    assert!(CampaignFile::parse(&pause).is_err());
}

#[test]
fn seed_world_digest_binds_sorted_file_content() {
    let workspace = tempfile::tempdir().expect("workspace");
    let seed = workspace.path().join("seed");
    fs::create_dir(&seed).expect("seed World");
    fs::create_dir(seed.join("nested")).expect("nested directory");
    fs::write(seed.join("nested/state.bin"), b"first").expect("seed state");
    let campaign =
        CampaignFile::parse(&support::campaign_text("bin/service", 18_080)).expect("campaign");
    let first = campaign
        .create_request(workspace.path())
        .expect("first request");
    let repeated = campaign
        .create_request(workspace.path())
        .expect("repeated request");
    assert_eq!(first.seed_world_digest, repeated.seed_world_digest);

    fs::write(seed.join("nested/state.bin"), b"second").expect("changed seed state");
    let changed = campaign
        .create_request(workspace.path())
        .expect("changed request");
    assert_ne!(first.seed_world_digest, changed.seed_world_digest);
}

#[cfg(unix)]
#[test]
fn seed_world_rejects_symbolic_links() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().expect("workspace");
    let seed = workspace.path().join("seed");
    fs::create_dir(&seed).expect("seed World");
    fs::write(workspace.path().join("outside"), b"state").expect("outside state");
    symlink("../outside", seed.join("linked")).expect("seed link");
    let campaign =
        CampaignFile::parse(&support::campaign_text("bin/service", 18_080)).expect("campaign");
    assert!(campaign.create_request(workspace.path()).is_err());
}

#[test]
fn kubernetes_dispatch_requires_an_empty_local_seed_world() {
    let workspace = tempfile::tempdir().expect("workspace");
    let seed = workspace.path().join("seed");
    fs::create_dir(&seed).expect("seed World");
    let campaign = CampaignFile::parse(&support::container_campaign_text("kubernetes", 18_080))
        .expect("Kubernetes campaign");
    let corpus = CaseStore::load(workspace.path(), &campaign).expect("case store");
    let campaign_id = support::CAMPAIGN_ID.parse().expect("campaign ID");
    CampaignAdapter::new(
        workspace.path(),
        campaign.clone(),
        corpus.clone(),
        campaign_id,
    )
    .expect("Kubernetes adapter");

    fs::write(seed.join("state.bin"), b"state").expect("seed state");
    assert!(CampaignAdapter::new(workspace.path(), campaign, corpus, campaign_id).is_err());
}
