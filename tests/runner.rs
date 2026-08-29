mod support;

use std::{
    cell::Cell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use reproit_core::{
    identity::Digest,
    model::{
        FuzzAction, FuzzCampaign, FuzzCasePlan, FuzzCasePlanFormat, FuzzSignal, fuzz_plan_digest,
    },
};
use reproit_fuzzer::{
    Error,
    adapter::{IsolationScope, TargetAdapter},
    runner::{Cancellation, CaseRunner, RunnerClock},
};

#[derive(Default)]
struct Calls {
    applies: usize,
    cleanups: usize,
    starts: usize,
}

struct MockAdapter {
    calls: Arc<Mutex<Calls>>,
    fail_apply: bool,
    fail_start: bool,
}

impl TargetAdapter for MockAdapter {
    type Case = ();

    fn isolation_scope(&self) -> IsolationScope {
        IsolationScope::Shared
    }

    fn validate(&self, _campaign: &FuzzCampaign) -> Result<(), Error> {
        Ok(())
    }

    fn restore_seed(&mut self, _campaign: &FuzzCampaign) -> Result<Self::Case, Error> {
        Ok(())
    }

    fn start(&mut self, _case: &mut Self::Case) -> Result<(), Error> {
        self.calls.lock().expect("calls").starts += 1;
        if self.fail_start {
            Err(Error::adapter("The mock start failed."))
        } else {
            Ok(())
        }
    }

    fn apply(&mut self, _case: &mut Self::Case, _action: &FuzzAction) -> Result<(), Error> {
        self.calls.lock().expect("calls").applies += 1;
        if self.fail_apply {
            Err(Error::adapter("The mock action failed."))
        } else {
            Ok(())
        }
    }

    fn observe(&mut self, _case: &mut Self::Case) -> Result<Vec<FuzzSignal>, Error> {
        Ok(vec![FuzzSignal::HttpStatus {
            service: "orders".to_owned(),
            status: 500,
        }])
    }

    fn cleanup(&mut self, _case: Self::Case) -> Result<(), Error> {
        self.calls.lock().expect("calls").cleanups += 1;
        Ok(())
    }
}

#[derive(Clone)]
struct FakeClock {
    now: Rc<Cell<Duration>>,
    waited: Rc<Cell<Duration>>,
}

impl FakeClock {
    fn new(now: Duration) -> Self {
        Self {
            now: Rc::new(Cell::new(now)),
            waited: Rc::new(Cell::new(Duration::ZERO)),
        }
    }
}

impl RunnerClock for FakeClock {
    type Moment = Duration;

    fn now(&self) -> Self::Moment {
        self.now.get()
    }

    fn elapsed(&self, start: Self::Moment) -> Duration {
        self.now.get().saturating_sub(start)
    }

    fn wait(&self, duration: Duration) {
        self.waited.set(self.waited.get() + duration);
        self.now.set(self.now.get() + duration);
    }
}

#[test]
fn cleanup_runs_after_success_start_failure_and_action_failure() {
    for (fail_start, fail_apply, succeeds) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
    ] {
        let calls = Arc::new(Mutex::new(Calls::default()));
        let adapter = MockAdapter {
            calls: Arc::clone(&calls),
            fail_apply,
            fail_start,
        };
        let campaign = support::prepared("bin/service", 18_080);
        let plan = plan(&campaign, 1);
        let clock = FakeClock::new(Duration::ZERO);
        let mut runner = CaseRunner::with_clock(adapter, campaign, clock);
        assert_eq!(
            runner.run_case(&plan, &Cancellation::default()).is_ok(),
            succeeds
        );
        assert_eq!(calls.lock().expect("calls").cleanups, 1);
    }
}

#[test]
fn cleanup_runs_after_cancellation_and_timeout() {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let campaign = support::prepared("bin/service", 18_080);
    let adapter = MockAdapter {
        calls: Arc::clone(&calls),
        fail_apply: false,
        fail_start: false,
    };
    let cancellation = Cancellation::default();
    cancellation.cancel();
    let mut runner =
        CaseRunner::with_clock(adapter, campaign.clone(), FakeClock::new(Duration::ZERO));
    assert!(runner.run_case(&plan(&campaign, 1), &cancellation).is_err());
    assert_eq!(calls.lock().expect("calls").cleanups, 1);

    let timeout_calls = Arc::new(Mutex::new(Calls::default()));
    let timeout_clock = AdvancingClock::default();
    let adapter = MockAdapter {
        calls: Arc::clone(&timeout_calls),
        fail_apply: false,
        fail_start: false,
    };
    let mut runner = CaseRunner::with_clock(adapter, campaign.clone(), timeout_clock);
    assert!(
        runner
            .run_case(&plan(&campaign, 1), &Cancellation::default())
            .is_err()
    );
    assert_eq!(timeout_calls.lock().expect("calls").cleanups, 1);
}

#[derive(Default)]
struct AdvancingClock {
    calls: Cell<u64>,
}

impl RunnerClock for AdvancingClock {
    type Moment = u64;

    fn now(&self) -> Self::Moment {
        let value = self.calls.get();
        self.calls.set(value + 1);
        value
    }

    fn elapsed(&self, _start: Self::Moment) -> Duration {
        Duration::from_secs(10)
    }

    fn wait(&self, _duration: Duration) {}
}

#[test]
fn action_rate_limit_waits_between_actions() {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let adapter = MockAdapter {
        calls,
        fail_apply: false,
        fail_start: false,
    };
    let campaign = support::prepared("bin/service", 18_080);
    let clock = FakeClock::new(Duration::ZERO);
    let waited = Rc::clone(&clock.waited);
    let mut runner = CaseRunner::with_clock(adapter, campaign.clone(), clock);
    runner
        .run_case(&plan(&campaign, 2), &Cancellation::default())
        .expect("case result");
    assert!(waited.get() >= Duration::from_millis(20));
}

fn plan(campaign: &reproit_fuzzer::campaign::PreparedCampaign, action_count: u16) -> FuzzCasePlan {
    let actions = (0..action_count)
        .map(|sequence| FuzzAction::SendHttp {
            body_digest: Digest::of(&[]),
            method: "POST".to_owned(),
            path: "/checkout".to_owned(),
            sequence,
            target: "orders".to_owned(),
        })
        .collect();
    let mut plan = FuzzCasePlan {
        actions,
        algorithm_version: 1,
        campaign_id: campaign.contract.campaign_id,
        case_id: support::case_id(),
        format: FuzzCasePlanFormat::V1,
        plan_digest: Digest::of(b"pending"),
        seed: 1,
        world_digest: campaign.contract.seed_world_digest,
    };
    plan.plan_digest = fuzz_plan_digest(&plan).expect("plan digest");
    plan
}
