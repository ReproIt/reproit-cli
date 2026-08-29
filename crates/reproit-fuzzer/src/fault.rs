use reproit_core::model::FuzzAction;

use crate::{Error, campaign::FaultPolicy};

pub fn action_is_allowed(action: &FuzzAction, policies: &[FaultPolicy]) -> bool {
    match action {
        FuzzAction::SendHttp { .. } | FuzzAction::SendQueue { .. } => true,
        FuzzAction::ProcessResume { target, .. } => policies.iter().any(|policy| {
            matches!(policy, FaultPolicy::ProcessPause { target: allowed, .. } if allowed == target)
        }),
        FuzzAction::HttpDelay {
            delay_ms, target, ..
        } => policies.iter().any(|policy| {
            matches!(
                policy,
                FaultPolicy::HttpDelay { maximum_ms, target: allowed }
                    if allowed == target && delay_ms <= maximum_ms
            )
        }),
        FuzzAction::HttpDrop { target, .. } => policies.iter().any(|policy| {
            matches!(policy, FaultPolicy::HttpDrop { target: allowed } if allowed == target)
        }),
        FuzzAction::HttpDuplicate { count, target, .. } => policies.iter().any(|policy| {
            matches!(
                policy,
                FaultPolicy::HttpDuplicate { maximum_count, target: allowed }
                    if allowed == target && count <= maximum_count
            )
        }),
        FuzzAction::HttpError { status, target, .. } => policies.iter().any(|policy| {
            matches!(
                policy,
                FaultPolicy::HttpError { status: allowed_status, target: allowed }
                    if allowed == target && status == allowed_status
            )
        }),
        FuzzAction::QueueDrop { queue, target, .. } => policies.iter().any(|policy| {
            matches!(
                policy,
                FaultPolicy::QueueDrop { queue: allowed_queue, target: allowed_target }
                    if allowed_queue == queue && allowed_target == target
            )
        }),
        FuzzAction::QueueDuplicate {
            count,
            queue,
            target,
            ..
        } => policies.iter().any(|policy| {
            matches!(
                policy,
                FaultPolicy::QueueDuplicate {
                    maximum_count,
                    queue: allowed_queue,
                    target: allowed_target,
                } if allowed_queue == queue
                    && allowed_target == target
                    && count <= maximum_count
            )
        }),
        FuzzAction::ProcessPause {
            duration_ms,
            target,
            ..
        } => policies.iter().any(|policy| {
            matches!(
                policy,
                FaultPolicy::ProcessPause { maximum_ms, target: allowed }
                    if allowed == target && duration_ms <= maximum_ms
            )
        }),
        FuzzAction::ProcessRestart { target, .. } => policies.iter().any(|policy| {
            matches!(policy, FaultPolicy::ProcessRestart { target: allowed } if allowed == target)
        }),
        FuzzAction::ProcessTerminate { target, .. } => policies.iter().any(|policy| {
            matches!(policy, FaultPolicy::ProcessTerminate { target: allowed } if allowed == target)
        }),
    }
}

pub fn require_allowed(action: &FuzzAction, policies: &[FaultPolicy]) -> Result<(), Error> {
    if action_is_allowed(action, policies) {
        return Ok(());
    }
    Err(Error::adapter(
        "The action is outside the campaign fault policy.",
    ))
}
