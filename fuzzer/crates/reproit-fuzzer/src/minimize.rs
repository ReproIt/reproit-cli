use std::collections::BTreeSet;

use reproit_core::model::{FuzzAction, FuzzCasePlan, FuzzCaseResult, FuzzSignal, fuzz_plan_digest};

use crate::Error;

pub fn minimize_case(case: &FuzzCasePlan, result: &FuzzCaseResult) -> Result<FuzzCasePlan, Error> {
    let relevant_targets = relevant_targets(result);
    let mut actions = case
        .actions
        .iter()
        .filter(|action| {
            relevant_targets.contains(action.target())
                || matches!(
                    action,
                    FuzzAction::SendHttp { .. } | FuzzAction::SendQueue { .. }
                )
        })
        .cloned()
        .collect::<Vec<_>>();
    if actions.is_empty() {
        actions.push(case.actions[0].clone());
    }
    for (sequence, action) in actions.iter_mut().enumerate() {
        set_sequence(
            action,
            u16::try_from(sequence).map_err(|_| {
                Error::new(
                    crate::ErrorCode::Bounds,
                    "The minimized action count is too large.",
                )
            })?,
        );
    }
    let mut minimized = case.clone();
    minimized.actions = actions;
    minimized.plan_digest = fuzz_plan_digest(&minimized)?;
    Ok(minimized)
}

fn relevant_targets(result: &FuzzCaseResult) -> BTreeSet<&str> {
    let mut targets = BTreeSet::new();
    if let Some(root) = &result.root_service {
        targets.insert(root.as_str());
    }
    for signal in &result.signals {
        let service = match signal {
            FuzzSignal::ProcessFailure { service }
            | FuzzSignal::RequestTimeout { service }
            | FuzzSignal::HttpStatus { service, .. }
            | FuzzSignal::InvalidHttpResponse { service }
            | FuzzSignal::DuplicateSideEffect { service, .. }
            | FuzzSignal::Invariant { service, .. } => service,
        };
        targets.insert(service.as_str());
    }
    targets
}

fn set_sequence(action: &mut FuzzAction, new_sequence: u16) {
    match action {
        FuzzAction::SendHttp { sequence, .. }
        | FuzzAction::SendQueue { sequence, .. }
        | FuzzAction::HttpDelay { sequence, .. }
        | FuzzAction::HttpDrop { sequence, .. }
        | FuzzAction::HttpReset { sequence, .. }
        | FuzzAction::HttpPartial { sequence, .. }
        | FuzzAction::HttpTruncate { sequence, .. }
        | FuzzAction::HttpTimeout { sequence, .. }
        | FuzzAction::HttpDuplicate { sequence, .. }
        | FuzzAction::HttpError { sequence, .. }
        | FuzzAction::QueueDrop { sequence, .. }
        | FuzzAction::QueueDuplicate { sequence, .. }
        | FuzzAction::QueueReorder { sequence, .. }
        | FuzzAction::ProcessPause { sequence, .. }
        | FuzzAction::ProcessResume { sequence, .. }
        | FuzzAction::ProcessRestart { sequence, .. }
        | FuzzAction::ProcessTerminate { sequence, .. } => *sequence = new_sequence,
    }
}
