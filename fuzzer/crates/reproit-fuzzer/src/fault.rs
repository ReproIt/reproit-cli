use reproit_core::model::FuzzAction;

use crate::{Error, campaign::FaultPolicy};

pub fn action_is_allowed(action: &FuzzAction, policies: &[FaultPolicy]) -> bool {
    match action {
        FuzzAction::SendHttp { .. } | FuzzAction::SendQueue { .. } => true,
        FuzzAction::HttpDelay { .. }
        | FuzzAction::HttpDrop { .. }
        | FuzzAction::HttpReset { .. }
        | FuzzAction::HttpPartial { .. }
        | FuzzAction::HttpTruncate { .. }
        | FuzzAction::HttpTimeout { .. }
        | FuzzAction::HttpDuplicate { .. }
        | FuzzAction::HttpError { .. } => http_action_is_allowed(action, policies),
        FuzzAction::QueueDrop { .. }
        | FuzzAction::QueueDuplicate { .. }
        | FuzzAction::QueueReorder { .. } => queue_action_is_allowed(action, policies),
        FuzzAction::ProcessPause { .. }
        | FuzzAction::ProcessResume { .. }
        | FuzzAction::ProcessRestart { .. }
        | FuzzAction::ProcessTerminate { .. } => process_action_is_allowed(action, policies),
    }
}

fn http_action_is_allowed(action: &FuzzAction, policies: &[FaultPolicy]) -> bool {
    policies.iter().any(|policy| match (action, policy) {
        (
            FuzzAction::HttpDelay {
                delay_ms, target, ..
            },
            FaultPolicy::HttpDelay {
                maximum_ms,
                target: allowed,
            },
        ) => allowed == target && delay_ms <= maximum_ms,
        (FuzzAction::HttpDrop { target, .. }, FaultPolicy::HttpDrop { target: allowed })
        | (FuzzAction::HttpReset { target, .. }, FaultPolicy::HttpReset { target: allowed }) => {
            allowed == target
        }
        (
            FuzzAction::HttpPartial {
                maximum_bytes,
                target,
                ..
            },
            FaultPolicy::HttpPartial {
                maximum_bytes: allowed_maximum,
                target: allowed,
            },
        )
        | (
            FuzzAction::HttpTruncate {
                maximum_bytes,
                target,
                ..
            },
            FaultPolicy::HttpTruncate {
                maximum_bytes: allowed_maximum,
                target: allowed,
            },
        ) => allowed == target && maximum_bytes <= allowed_maximum,
        (
            FuzzAction::HttpTimeout {
                maximum_ms, target, ..
            },
            FaultPolicy::HttpTimeout {
                maximum_ms: allowed_maximum,
                target: allowed,
            },
        ) => allowed == target && maximum_ms <= allowed_maximum,
        (
            FuzzAction::HttpDuplicate { count, target, .. },
            FaultPolicy::HttpDuplicate {
                maximum_count,
                target: allowed,
            },
        ) => allowed == target && count <= maximum_count,
        (
            FuzzAction::HttpError { status, target, .. },
            FaultPolicy::HttpError {
                status: allowed_status,
                target: allowed,
            },
        ) => allowed == target && status == allowed_status,
        _ => false,
    })
}

fn queue_action_is_allowed(action: &FuzzAction, policies: &[FaultPolicy]) -> bool {
    policies.iter().any(|policy| match (action, policy) {
        (
            FuzzAction::QueueDrop { queue, target, .. },
            FaultPolicy::QueueDrop {
                queue: allowed_queue,
                target: allowed_target,
            },
        )
        | (
            FuzzAction::QueueReorder { queue, target, .. },
            FaultPolicy::QueueReorder {
                queue: allowed_queue,
                target: allowed_target,
            },
        ) => allowed_queue == queue && allowed_target == target,
        (
            FuzzAction::QueueDuplicate {
                count,
                queue,
                target,
                ..
            },
            FaultPolicy::QueueDuplicate {
                maximum_count,
                queue: allowed_queue,
                target: allowed_target,
            },
        ) => allowed_queue == queue && allowed_target == target && count <= maximum_count,
        _ => false,
    })
}

fn process_action_is_allowed(action: &FuzzAction, policies: &[FaultPolicy]) -> bool {
    policies.iter().any(|policy| match (action, policy) {
        (
            FuzzAction::ProcessPause {
                duration_ms,
                target,
                ..
            },
            FaultPolicy::ProcessPause {
                maximum_ms,
                target: allowed,
            },
        ) => allowed == target && duration_ms <= maximum_ms,
        (
            FuzzAction::ProcessResume { target, .. },
            FaultPolicy::ProcessPause {
                target: allowed, ..
            },
        )
        | (
            FuzzAction::ProcessRestart { target, .. },
            FaultPolicy::ProcessRestart { target: allowed },
        )
        | (
            FuzzAction::ProcessTerminate { target, .. },
            FaultPolicy::ProcessTerminate { target: allowed },
        ) => allowed == target,
        _ => false,
    })
}

pub fn require_allowed(action: &FuzzAction, policies: &[FaultPolicy]) -> Result<(), Error> {
    if action_is_allowed(action, policies) {
        return Ok(());
    }
    Err(Error::adapter(
        "The action is outside the campaign fault policy.",
    ))
}
