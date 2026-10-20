use reproit_core::model::FuzzSignal;

use crate::campaign::OraclePolicy;

pub fn matching_signals(policies: &[OraclePolicy], observed: &[FuzzSignal]) -> Vec<FuzzSignal> {
    observed
        .iter()
        .filter(|signal| policies.iter().any(|policy| matches_policy(policy, signal)))
        .cloned()
        .collect()
}

fn matches_policy(policy: &OraclePolicy, signal: &FuzzSignal) -> bool {
    matches!(
        (policy, signal),
        (
            OraclePolicy::ProcessFailure,
            FuzzSignal::ProcessFailure { .. }
        ) | (
            OraclePolicy::RequestTimeout,
            FuzzSignal::RequestTimeout { .. }
        ) | (
            OraclePolicy::InvalidHttpResponse,
            FuzzSignal::InvalidHttpResponse { .. }
        )
    ) || matches!(
        (policy, signal),
        (
            OraclePolicy::HttpStatus { status: expected },
            FuzzSignal::HttpStatus { status: actual, .. }
        ) if expected == actual
    ) || matches!(
        (policy, signal),
        (
            OraclePolicy::DuplicateSideEffect { signal: expected },
            FuzzSignal::DuplicateSideEffect { signal: actual, .. }
        ) | (
            OraclePolicy::Invariant { signal: expected },
            FuzzSignal::Invariant { signal: actual, .. }
        ) if expected == actual
    )
}
