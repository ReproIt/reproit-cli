use std::{
    thread,
    time::{Duration, Instant},
};

use reproit_core::model::{FuzzAction, FuzzCampaign, FuzzSignal};

use crate::{Error, ErrorCode, case_plan::CaseStore};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum IsolationScope {
    ProcessNetworkAndWorld,
    Shared,
}

pub trait TargetAdapter {
    type Case;

    fn isolation_scope(&self) -> IsolationScope;

    fn validate(&self, campaign: &FuzzCampaign) -> Result<(), Error>;

    fn payload_bytes(&self, _action: &FuzzAction) -> Result<u64, Error> {
        Ok(0)
    }

    fn sync_corpus(&mut self, _corpus: &CaseStore) -> Result<(), Error> {
        Ok(())
    }

    fn set_operation_timeout(&mut self, _timeout: Duration) -> Result<(), Error> {
        Ok(())
    }

    fn restore_seed(&mut self, campaign: &FuzzCampaign) -> Result<Self::Case, Error>;

    fn start(&mut self, case: &mut Self::Case) -> Result<(), Error>;

    fn apply(&mut self, case: &mut Self::Case, action: &FuzzAction) -> Result<(), Error>;

    fn observe(&mut self, case: &mut Self::Case) -> Result<Vec<FuzzSignal>, Error>;

    fn cleanup(&mut self, case: Self::Case) -> Result<(), Error>;
}

#[derive(Debug, Clone, Copy)]
pub struct OperationDeadline {
    deadline: Instant,
}

impl OperationDeadline {
    pub fn new(timeout: Duration) -> Result<Self, Error> {
        if timeout.is_zero() {
            return Err(timeout_error());
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| Error::new(ErrorCode::Bounds, "The operation deadline overflowed."))?;
        Ok(Self { deadline })
    }

    pub fn remaining(self) -> Result<Duration, Error> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(timeout_error)
    }

    pub fn wait(self, duration: Duration) -> Result<(), Error> {
        if duration.is_zero() {
            return Ok(());
        }
        if duration >= self.remaining()? {
            return Err(timeout_error());
        }
        thread::sleep(duration);
        Ok(())
    }
}

fn timeout_error() -> Error {
    Error::new(ErrorCode::Timeout, "The case reached its time limit.")
}
