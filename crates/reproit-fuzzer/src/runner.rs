use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use reproit_core::model::{
    FuzzCasePlan, FuzzCaseResult, FuzzCleanup, FuzzOutcome, FuzzResultFormat, FuzzSignal,
};

use crate::{
    Error, ErrorCode, adapter::TargetAdapter, campaign::PreparedCampaign, fault::require_allowed,
    limits::Usage, oracle::matching_signals,
};

#[derive(Clone, Default)]
pub struct Cancellation {
    cancelled: Arc<AtomicBool>,
}

impl Cancellation {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

pub trait RunnerClock {
    type Moment: Copy;

    fn now(&self) -> Self::Moment;

    fn elapsed(&self, start: Self::Moment) -> Duration;

    fn wait(&self, duration: Duration);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl RunnerClock for SystemClock {
    type Moment = Instant;

    fn now(&self) -> Self::Moment {
        Instant::now()
    }

    fn elapsed(&self, start: Self::Moment) -> Duration {
        start.elapsed()
    }

    fn wait(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

pub struct CaseRunner<A, C = SystemClock>
where
    C: RunnerClock,
{
    adapter: A,
    campaign: PreparedCampaign,
    clock: C,
    previous_campaign_action: Option<C::Moment>,
}

impl<A> CaseRunner<A, SystemClock>
where
    A: TargetAdapter,
{
    pub fn new(adapter: A, campaign: PreparedCampaign) -> Self {
        Self {
            adapter,
            campaign,
            clock: SystemClock,
            previous_campaign_action: None,
        }
    }
}

impl<A, C> CaseRunner<A, C>
where
    A: TargetAdapter,
    C: RunnerClock,
{
    pub fn with_clock(adapter: A, campaign: PreparedCampaign, clock: C) -> Self {
        Self {
            adapter,
            campaign,
            clock,
            previous_campaign_action: None,
        }
    }

    pub fn adapter(&self) -> &A {
        &self.adapter
    }

    pub fn adapter_mut(&mut self) -> &mut A {
        &mut self.adapter
    }

    pub fn run_case(
        &mut self,
        plan: &FuzzCasePlan,
        cancellation: &Cancellation,
    ) -> Result<FuzzCaseResult, Error> {
        use reproit_core::model::Validate as _;

        plan.validate()?;
        if plan.campaign_id != self.campaign.contract.campaign_id {
            return Err(Error::new(
                ErrorCode::Campaign,
                "The case belongs to another campaign.",
            ));
        }
        self.adapter.validate(&self.campaign.contract)?;
        let mut case = self.adapter.restore_seed(&self.campaign.contract)?;
        let execution = self.execute(&mut case, plan, cancellation);
        let cleanup = self.adapter.cleanup(case);
        if cleanup.is_err() {
            return Err(Error::new(
                ErrorCode::Cleanup,
                "The target cleanup did not complete.",
            ));
        }
        let signals = execution?;
        let matched = matching_signals(&self.campaign.file.oracle, &signals);
        let root_service = matched.first().map(signal_service).map(str::to_owned);
        Ok(FuzzCaseResult {
            campaign_id: plan.campaign_id,
            capture_ids: Vec::new(),
            case_id: plan.case_id,
            cleanup: FuzzCleanup::Complete,
            format: FuzzResultFormat::V1,
            outcome: if matched.is_empty() {
                FuzzOutcome::Passed
            } else {
                FuzzOutcome::Found
            },
            plan_digest: plan.plan_digest,
            root_service,
            signals: matched,
        })
    }

    fn execute(
        &mut self,
        case: &mut A::Case,
        plan: &FuzzCasePlan,
        cancellation: &Cancellation,
    ) -> Result<Vec<FuzzSignal>, Error> {
        let started = self.clock.now();
        let minimum_interval = Duration::from_secs_f64(
            1.0 / f64::from(self.campaign.limits.campaign.max_actions_per_second),
        );
        let mut usage = Usage::default();

        self.adapter
            .set_operation_timeout(self.remaining(started)?)?;
        self.adapter.start(case)?;
        for action in &plan.actions {
            if cancellation.is_cancelled() {
                return Err(Error::new(
                    ErrorCode::Cancelled,
                    "The campaign was cancelled.",
                ));
            }
            if self.clock.elapsed(started) >= self.campaign.limits.case_duration() {
                return Err(Error::new(
                    ErrorCode::Timeout,
                    "The case reached its time limit.",
                ));
            }
            require_allowed(action, &self.campaign.file.fault_policy)?;
            usage.reserve_action(&self.campaign.limits)?;
            usage.reserve_payload(self.adapter.payload_bytes(action)?, &self.campaign.limits)?;
            if matches!(
                action,
                reproit_core::model::FuzzAction::ProcessRestart { .. }
            ) {
                usage.reserve_restart(&self.campaign.limits)?;
            }
            if let Some(previous) = self.previous_campaign_action {
                let elapsed = self.clock.elapsed(previous);
                if let Some(remaining) = minimum_interval.checked_sub(elapsed) {
                    self.clock.wait(remaining);
                }
            }
            if cancellation.is_cancelled() {
                return Err(Error::new(
                    ErrorCode::Cancelled,
                    "The campaign was cancelled.",
                ));
            }
            if self.clock.elapsed(started) >= self.campaign.limits.case_duration() {
                return Err(Error::new(
                    ErrorCode::Timeout,
                    "The case reached its time limit.",
                ));
            }
            self.adapter
                .set_operation_timeout(self.remaining(started)?)?;
            self.adapter.apply(case, action)?;
            self.remaining(started)?;
            self.previous_campaign_action = Some(self.clock.now());
        }
        self.adapter
            .set_operation_timeout(self.remaining(started)?)?;
        self.adapter.observe(case)
    }

    fn remaining(&self, started: C::Moment) -> Result<Duration, Error> {
        self.campaign
            .limits
            .case_duration()
            .checked_sub(self.clock.elapsed(started))
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| Error::new(ErrorCode::Timeout, "The case reached its time limit."))
    }
}

fn signal_service(signal: &FuzzSignal) -> &str {
    match signal {
        FuzzSignal::ProcessFailure { service }
        | FuzzSignal::RequestTimeout { service }
        | FuzzSignal::HttpStatus { service, .. }
        | FuzzSignal::InvalidHttpResponse { service }
        | FuzzSignal::DuplicateSideEffect { service, .. }
        | FuzzSignal::Invariant { service, .. } => service,
    }
}
