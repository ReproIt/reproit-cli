mod support;

use std::{
    fs,
    net::TcpListener,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

use reproit_cloud_api::{FuzzCampaignGrant, FuzzCampaignGrantFormat, FuzzCaseAccepted};
use reproit_core::model::FuzzCaseState;
use reproit_fuzzer::{
    campaign::CampaignFile,
    coordinator::{CampaignLaunch, CaseReporter, run_campaign},
    runner::Cancellation,
};

struct Reporter {
    accepted: Vec<FuzzCaseAccepted>,
    results: Vec<reproit_core::model::FuzzCaseResult>,
}

impl CaseReporter for Reporter {
    fn report(
        &mut self,
        result: &reproit_core::model::FuzzCaseResult,
    ) -> Result<FuzzCaseAccepted, reproit_fuzzer::Error> {
        let accepted = FuzzCaseAccepted {
            campaign_id: result.campaign_id,
            case_id: result.case_id,
            state: if result.outcome == reproit_core::model::FuzzOutcome::Found {
                FuzzCaseState::Found
            } else {
                FuzzCaseState::Complete
            },
        };
        self.results.push(result.clone());
        self.accepted.push(accepted.clone());
        Ok(accepted)
    }
}

#[test]
fn coordinator_runs_and_reports_one_bounded_native_case() {
    let _guard = coordinator_test_lock();
    let workspace = tempfile::tempdir().expect("campaign workspace");
    fs::create_dir_all(workspace.path().join("bin")).expect("binary directory");
    fs::create_dir(workspace.path().join("seed")).expect("seed World");
    let program_name = if cfg!(windows) {
        "bin/service.exe"
    } else {
        "bin/service"
    };
    let target_program = workspace.path().join(program_name);
    fs::copy(env!("CARGO_BIN_EXE_fixture-http-service"), &target_program)
        .expect("copy fixture service");
    make_executable(&target_program);
    let port = available_port();
    let text =
        support::campaign_text(program_name, port).replace("max_cases = 10", "max_cases = 1");
    let campaign = CampaignFile::parse(&text).expect("campaign");
    let launch = CampaignLaunch {
        bearer_token: "test-token".to_owned(),
        campaign_grant: FuzzCampaignGrant {
            campaign_id: support::CAMPAIGN_ID.parse().expect("campaign ID"),
            expires_at: "2098-01-01T00:00:00.000Z".parse().expect("expiry"),
            format: FuzzCampaignGrantFormat::V1,
            grant: reproit_core::crypto::encode_base64url(&[9_u8; 32]),
            project_id: "prj_01890f3e-7b1e-7cc0-8a1b-123456789abc"
                .parse()
                .expect("project ID"),
            service_id: "svc_01890f3e-7b1f-7cc0-8a1b-123456789abc"
                .parse()
                .expect("service ID"),
        },
        cloud_origin: "https://cloud.invalid/".to_owned(),
        format: "reproit.fuzz-launch.v1".to_owned(),
        production_authorization: None,
        seed: 7,
    };
    let mut reporter = Reporter {
        accepted: Vec::new(),
        results: Vec::new(),
    };
    let summary = run_campaign(
        workspace.path(),
        campaign,
        &launch,
        &mut reporter,
        &Cancellation::default(),
    )
    .expect("campaign run");
    assert_eq!(summary.cases_reported, 1);
    assert_eq!(summary.cases_found, 1, "result: {:?}", reporter.results);
    assert_eq!(reporter.accepted.len(), 1);
    assert_eq!(reporter.accepted[0].state, FuzzCaseState::Found);
    assert_eq!(
        fs::read_dir(workspace.path().join(".reproit/fuzz-cases"))
            .expect("case state directory")
            .count(),
        0
    );
}

#[test]
fn coordinator_reports_a_nondeterministic_replay_as_unstable() {
    let _guard = coordinator_test_lock();
    let workspace = tempfile::tempdir().expect("campaign workspace");
    fs::create_dir_all(workspace.path().join("bin")).expect("binary directory");
    fs::create_dir(workspace.path().join("seed")).expect("seed World");
    let program_name = if cfg!(windows) {
        "bin/service.exe"
    } else {
        "bin/service"
    };
    let target_program = workspace.path().join(program_name);
    fs::copy(env!("CARGO_BIN_EXE_fixture-http-service"), &target_program)
        .expect("copy fixture service");
    make_executable(&target_program);
    let port = available_port();
    let text = support::campaign_text(program_name, port)
        .replace("max_cases = 10", "max_cases = 1")
        .replace(
            &format!("arguments = [\"127.0.0.1:{port}\"]"),
            &format!("arguments = [\"127.0.0.1:{port}\", \"alternate\"]"),
        );
    let campaign = CampaignFile::parse(&text).expect("campaign");
    let launch = test_launch();
    let mut reporter = Reporter {
        accepted: Vec::new(),
        results: Vec::new(),
    };

    let summary = run_campaign(
        workspace.path(),
        campaign,
        &launch,
        &mut reporter,
        &Cancellation::default(),
    )
    .expect("campaign run");

    assert_eq!(summary.cases_reported, 1);
    assert_eq!(summary.cases_found, 0);
    assert_eq!(reporter.results.len(), 1);
    assert_eq!(
        reporter.results[0].outcome,
        reproit_core::model::FuzzOutcome::Unstable
    );
    assert_eq!(reporter.accepted[0].state, FuzzCaseState::Complete);
}

fn test_launch() -> CampaignLaunch {
    CampaignLaunch {
        bearer_token: "test-token".to_owned(),
        campaign_grant: FuzzCampaignGrant {
            campaign_id: support::CAMPAIGN_ID.parse().expect("campaign ID"),
            expires_at: "2098-01-01T00:00:00.000Z".parse().expect("expiry"),
            format: FuzzCampaignGrantFormat::V1,
            grant: reproit_core::crypto::encode_base64url(&[9_u8; 32]),
            project_id: "prj_01890f3e-7b1e-7cc0-8a1b-123456789abc"
                .parse()
                .expect("project ID"),
            service_id: "svc_01890f3e-7b1f-7cc0-8a1b-123456789abc"
                .parse()
                .expect("service ID"),
        },
        cloud_origin: "https://cloud.invalid/".to_owned(),
        format: "reproit.fuzz-launch.v1".to_owned(),
        production_authorization: None,
        seed: 7,
    }
}

fn available_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral port");
    listener.local_addr().expect("local address").port()
}

fn coordinator_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .expect("test lock")
}

#[cfg(unix)]
fn make_executable(path: &PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let mut permissions = fs::metadata(path).expect("fixture metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("executable fixture");
}

#[cfg(not(unix))]
fn make_executable(_path: &PathBuf) {}
