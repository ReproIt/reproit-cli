mod support;

use std::{fs, path::Path};

use reproit_fuzzer::{ErrorCode, campaign::CampaignFile, search};

fn campaign(workspace: &Path, output_bytes: usize) -> CampaignFile {
    fs::create_dir(workspace.join("corpus")).unwrap();
    let program = format!("target{}", std::env::consts::EXE_SUFFIX);
    fs::copy(
        env!("CARGO_BIN_EXE_fixture-http-service"),
        workspace.join(&program),
    )
    .unwrap();
    let text = format!(
        "{}\n[search]\nengine = \"lib-fuzzer\"\nprogram = \"{program}\"\narguments = [\"--search-output\", \"{output_bytes}\"]\n",
        support::campaign_text("bin/service", 18080)
    );
    CampaignFile::parse(&text).unwrap()
}

#[test]
fn search_accepts_exact_output_limit_and_rejects_one_byte_over() {
    for count in [4096, 4097] {
        let workspace = tempfile::tempdir().unwrap();
        let campaign = campaign(workspace.path(), count);
        let mut limits = campaign.execution_limits();
        limits.max_output_bytes = 4096;
        let result = search::run(workspace.path(), &campaign, &limits, None);
        if count == 4096 {
            assert!(result.unwrap().unwrap().status.success());
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::Bounds, "{error}");
        }
        assert_eq!(
            fs::metadata(workspace.path().join(".reproit/search-output/engine.log"))
                .unwrap()
                .len(),
            4096
        );
    }
}

#[test]
fn production_search_requires_authorization_before_output_creation() {
    let workspace = tempfile::tempdir().unwrap();
    let mut campaign = campaign(workspace.path(), 0);
    campaign.target_environment = reproit_fuzzer::campaign::TargetEnvironment::Production;
    let limits = campaign.execution_limits();
    assert!(search::run(workspace.path(), &campaign, &limits, None).is_err());
    assert!(search::run(workspace.path(), &campaign, &limits, Some("")).is_err());
    assert!(!workspace.path().join(".reproit").exists());
    assert!(
        search::run(workspace.path(), &campaign, &limits, Some("authorized"))
            .unwrap()
            .unwrap()
            .status
            .success()
    );
}

#[cfg(unix)]
#[test]
fn search_rejects_linked_output_parents_without_deleting_external_files() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let campaign = campaign(workspace.path(), 0);
    fs::create_dir(outside.path().join("search-output")).unwrap();
    let sentinel = outside.path().join("search-output/sentinel");
    fs::write(&sentinel, b"preserve").unwrap();
    std::os::unix::fs::symlink(outside.path(), workspace.path().join(".reproit")).unwrap();
    assert!(
        search::run(
            workspace.path(),
            &campaign,
            &campaign.execution_limits(),
            None
        )
        .is_err()
    );
    assert_eq!(fs::read(sentinel).unwrap(), b"preserve");
}

#[test]
fn search_stops_descendants_after_parent_exit_and_timeout() {
    for mode in ["exit", "wait"] {
        let workspace = tempfile::tempdir().unwrap();
        let marker = workspace.path().join("ready");
        let mut campaign = campaign(workspace.path(), 0);
        campaign.search.arguments = vec![
            "--search-descendant".to_owned(),
            marker.to_str().unwrap().to_owned(),
            mode.to_owned(),
        ];
        let mut limits = campaign.execution_limits();
        limits.campaign.max_cases = 1;
        limits.campaign.max_case_seconds = 1;
        let result = search::run(workspace.path(), &campaign, &limits, None);
        if mode == "exit" {
            assert!(result.unwrap().unwrap().status.success());
        } else {
            assert_eq!(result.unwrap_err().code, ErrorCode::Timeout);
        }
        let port: u16 = fs::read_to_string(marker).unwrap().parse().unwrap();
        std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    }
}
