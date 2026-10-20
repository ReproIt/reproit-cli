mod support;

use std::{fs, net::TcpListener, path::PathBuf};

use reproit_core::{
    identity::Digest,
    model::{FuzzAction, FuzzCasePlan, FuzzCasePlanFormat, FuzzOutcome, fuzz_plan_digest},
};
use reproit_fuzzer::{
    adapter::TargetAdapter as _,
    adapters::process::NativeProcessAdapter,
    campaign::CampaignFile,
    case_plan::CaseStore,
    runner::{Cancellation, CaseRunner},
    seed::{FuzzEngine, SeededMutationalEngine},
};

#[test]
fn native_process_runs_http_oracle_and_removes_case_state() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir_all(workspace.path().join("bin")).expect("binary directory");
    fs::create_dir(workspace.path().join("seed")).expect("seed World");
    let program_name = if cfg!(windows) {
        "bin/service.exe"
    } else {
        "bin/service"
    };
    let target_program = workspace.path().join(program_name);
    fs::copy(env!("CARGO_BIN_EXE_fixture-http-service"), &target_program).expect("fixture service");
    make_executable(&target_program);
    let port = available_port();
    let campaign_text = support::campaign_text(program_name, port).replace(
        "[[oracle]]",
        "[[fault_policy]]\nkind = \"process-pause\"\n\
         target = \"orders\"\nmaximum_ms = 10\n\n[[oracle]]",
    );
    let campaign = CampaignFile::parse(&campaign_text).expect("campaign");
    let prepared = campaign
        .prepare(
            workspace.path(),
            support::CAMPAIGN_ID.parse().expect("campaign ID"),
        )
        .expect("prepared campaign");
    let mut corpus = CaseStore::load(workspace.path(), &campaign).expect("corpus");
    corpus
        .insert(Vec::new(), campaign.limits.max_payload_bytes)
        .expect("empty payload");
    let adapter = NativeProcessAdapter::new(
        workspace.path(),
        campaign,
        corpus,
        None,
        prepared.contract.campaign_id,
    )
    .expect("process adapter");
    let mut plan = FuzzCasePlan {
        actions: vec![
            FuzzAction::ProcessPause {
                duration_ms: 1,
                sequence: 0,
                target: "orders".to_owned(),
            },
            FuzzAction::SendHttp {
                body_digest: Digest::of(&[]),
                method: "POST".to_owned(),
                path: "/checkout".to_owned(),
                sequence: 1,
                target: "orders".to_owned(),
            },
        ],
        algorithm_version: 1,
        campaign_id: prepared.contract.campaign_id,
        case_id: support::case_id(),
        format: FuzzCasePlanFormat::V1,
        plan_digest: Digest::of(b"pending"),
        seed: 1,
        world_digest: prepared.contract.seed_world_digest,
    };
    plan.plan_digest = fuzz_plan_digest(&plan).expect("plan digest");
    let mut runner = CaseRunner::new(adapter, prepared);
    let result = runner
        .run_case(&plan, &Cancellation::default())
        .expect("case result");
    assert_eq!(result.outcome, FuzzOutcome::Found);
    assert_eq!(result.root_service.as_deref(), Some("orders"));
    let case_root = workspace.path().join(".reproit/fuzz-cases");
    assert_eq!(fs::read_dir(case_root).expect("case root").count(), 0);
}

#[test]
fn native_process_receives_mutated_engine_payloads() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir_all(workspace.path().join("bin")).expect("binary directory");
    fs::create_dir(workspace.path().join("seed")).expect("seed World");
    fs::write(workspace.path().join("payload.bin"), b"payload").expect("payload");
    let program_name = if cfg!(windows) {
        "bin/service.exe"
    } else {
        "bin/service"
    };
    let target_program = workspace.path().join(program_name);
    fs::copy(env!("CARGO_BIN_EXE_fixture-http-service"), &target_program).expect("fixture service");
    make_executable(&target_program);
    let campaign_text = support::campaign_text(program_name, available_port()).replace(
        "path = \"/checkout\"",
        "path = \"/checkout\"\nbody_template = \"payload.bin\"",
    );
    let campaign = CampaignFile::parse(&campaign_text).expect("campaign");
    let prepared = campaign
        .prepare(
            workspace.path(),
            support::CAMPAIGN_ID.parse().expect("campaign ID"),
        )
        .expect("prepared campaign");
    let corpus = CaseStore::load(workspace.path(), &campaign).expect("corpus");
    let mut engine =
        SeededMutationalEngine::new(prepared.clone(), corpus.clone(), 17).expect("engine");
    // The first case uses the original payload to establish the baseline.
    engine
        .next_case()
        .expect("baseline plan")
        .expect("baseline case");
    let plan = engine.next_case().expect("case plan").expect("one case");
    let action = plan
        .actions
        .iter()
        .find(|action| matches!(action, FuzzAction::SendHttp { .. }))
        .expect("HTTP action");
    let mutated_bytes = match action {
        FuzzAction::SendHttp { body_digest, .. } => engine.corpus().get(*body_digest),
        _ => None,
    }
    .expect("mutated payload");
    assert_ne!(mutated_bytes, b"payload");

    let mut adapter = NativeProcessAdapter::new(
        workspace.path(),
        campaign,
        corpus,
        None,
        prepared.contract.campaign_id,
    )
    .expect("process adapter");
    assert!(adapter.payload_bytes(action).is_err());
    adapter.sync_corpus(engine.corpus()).expect("corpus sync");
    assert_eq!(
        adapter.payload_bytes(action).expect("payload size"),
        mutated_bytes.len() as u64,
    );
}

#[test]
fn native_process_delivers_queue_context_and_bounded_duplicates() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir_all(workspace.path().join("bin")).expect("binary directory");
    fs::create_dir(workspace.path().join("seed")).expect("seed World");
    let program_name = if cfg!(windows) {
        "bin/service.exe"
    } else {
        "bin/service"
    };
    let target_program = workspace.path().join(program_name);
    fs::copy(env!("CARGO_BIN_EXE_fixture-http-service"), &target_program).expect("fixture service");
    make_executable(&target_program);
    let campaign = CampaignFile::parse(&support::queue_campaign_text(
        program_name,
        available_port(),
    ))
    .expect("queue campaign");
    let prepared = campaign
        .prepare(
            workspace.path(),
            support::CAMPAIGN_ID.parse().expect("campaign ID"),
        )
        .expect("prepared campaign");
    let corpus = CaseStore::load(workspace.path(), &campaign).expect("corpus");
    let mut adapter = NativeProcessAdapter::new(
        workspace.path(),
        campaign,
        corpus,
        Some("signed-context".to_owned()),
        prepared.contract.campaign_id,
    )
    .expect("process adapter");
    let mut case = adapter
        .restore_seed(&prepared.contract)
        .expect("restored case");
    adapter
        .apply(
            &mut case,
            &FuzzAction::QueueDuplicate {
                count: 3,
                queue: "payments".to_owned(),
                sequence: 0,
                target: "orders".to_owned(),
            },
        )
        .expect("queue fault");
    adapter
        .apply(
            &mut case,
            &FuzzAction::SendQueue {
                payload_digest: Digest::of(&[]),
                queue: "payments".to_owned(),
                sequence: 1,
                target: "orders".to_owned(),
            },
        )
        .expect("queue delivery");
    for _ in 0..3 {
        let work = case
            .take_delivered_work("orders", "payments")
            .expect("delivered work");
        assert_eq!(
            work.metadata
                .get("reproit.fuzz.context")
                .map(String::as_str),
            Some("signed-context")
        );
    }
    assert!(case.take_delivered_work("orders", "payments").is_none());
    adapter.cleanup(case).expect("queue cleanup");
}

#[test]
fn native_process_starts_two_services_and_one_dependency() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir_all(workspace.path().join("bin")).expect("binary directory");
    fs::create_dir(workspace.path().join("seed")).expect("seed World");
    let program_name = if cfg!(windows) {
        "bin/service.exe"
    } else {
        "bin/service"
    };
    let target_program = workspace.path().join(program_name);
    fs::copy(env!("CARGO_BIN_EXE_fixture-http-service"), &target_program).expect("fixture service");
    make_executable(&target_program);
    let ports = available_ports();
    let extra_services = format!(
        r#"[[target.service]]
name = "payments"
program = "{program_name}"
arguments = ["127.0.0.1:{}"]
listen = "127.0.0.1:{}"

[[target.service]]
name = "inventory"
program = "{program_name}"
arguments = ["127.0.0.1:{}"]
listen = "127.0.0.1:{}"

[[workload]]"#,
        ports[1], ports[1], ports[2], ports[2]
    );
    let campaign_text =
        support::campaign_text(program_name, ports[0]).replacen("[[workload]]", &extra_services, 1);
    let campaign = CampaignFile::parse(&campaign_text).expect("campaign");
    let prepared = campaign
        .prepare(
            workspace.path(),
            support::CAMPAIGN_ID.parse().expect("campaign ID"),
        )
        .expect("prepared campaign");
    let corpus = CaseStore::load(workspace.path(), &campaign).expect("corpus");
    let mut adapter = NativeProcessAdapter::new(
        workspace.path(),
        campaign,
        corpus,
        None,
        prepared.contract.campaign_id,
    )
    .expect("process adapter");
    let mut case = adapter
        .restore_seed(&prepared.contract)
        .expect("restored case");

    adapter.start(&mut case).expect("three processes");
    adapter.cleanup(case).expect("process cleanup");

    for port in ports {
        TcpListener::bind(("127.0.0.1", port)).expect("released service port");
    }
}

fn available_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral port");
    listener.local_addr().expect("local address").port()
}

fn available_ports() -> [u16; 3] {
    let listeners = (0..3)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("ephemeral port"))
        .collect::<Vec<_>>();
    let ports = listeners
        .iter()
        .map(|listener| listener.local_addr().expect("local address").port())
        .collect::<Vec<_>>();
    [ports[0], ports[1], ports[2]]
}

#[cfg(unix)]
fn make_executable(path: &PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("executable fixture");
}

#[cfg(not(unix))]
fn make_executable(_path: &PathBuf) {}
