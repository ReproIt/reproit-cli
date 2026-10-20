mod support;

use reproit_core::{
    identity::Digest,
    model::{
        FuzzAction, FuzzCasePlan, FuzzCasePlanFormat, FuzzCaseResult, FuzzCleanup, FuzzOutcome,
        FuzzResultFormat, FuzzSignal, Validate, fuzz_plan_digest,
    },
};
use reproit_fuzzer::minimize::minimize_case;

#[test]
fn minimization_retains_requests_and_failure_targets() {
    let campaign = support::prepared("bin/service", 18_080);
    let mut plan = FuzzCasePlan {
        actions: vec![
            FuzzAction::SendHttp {
                body_digest: Digest::of(&[]),
                method: "POST".to_owned(),
                path: "/checkout".to_owned(),
                sequence: 0,
                target: "orders".to_owned(),
            },
            FuzzAction::HttpDelay {
                delay_ms: 10,
                sequence: 1,
                target: "payments".to_owned(),
            },
            FuzzAction::ProcessTerminate {
                sequence: 2,
                target: "orders".to_owned(),
            },
        ],
        algorithm_version: 1,
        campaign_id: campaign.contract.campaign_id,
        case_id: support::case_id(),
        format: FuzzCasePlanFormat::V1,
        plan_digest: Digest::of(b"pending"),
        seed: 7,
        world_digest: campaign.contract.seed_world_digest,
    };
    plan.plan_digest = fuzz_plan_digest(&plan).expect("digest");
    let result = FuzzCaseResult {
        campaign_id: plan.campaign_id,
        capture_ids: Vec::new(),
        case_id: plan.case_id,
        cleanup: FuzzCleanup::Complete,
        format: FuzzResultFormat::V1,
        outcome: FuzzOutcome::Found,
        plan_digest: plan.plan_digest,
        root_service: Some("orders".to_owned()),
        signals: vec![FuzzSignal::ProcessFailure {
            service: "orders".to_owned(),
        }],
    };

    let minimized = minimize_case(&plan, &result).expect("minimized case");
    minimized.validate().expect("valid minimized case");
    assert_eq!(minimized.actions.len(), 2);
    assert_ne!(minimized.plan_digest, plan.plan_digest);
}
