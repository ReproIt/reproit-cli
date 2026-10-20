use std::time::Duration;

use reproit_core::model::FuzzCampaignLimits;

use crate::{Error, ErrorCode};

pub const MAX_PROCESSES: u16 = 64;
pub const MAX_OUTPUT_BYTES: u64 = 16_777_216;
pub const MAX_FAULT_DURATION_MS: u64 = 3_600_000;
pub const MAX_RESTARTS: u16 = 1_024;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ExecutionLimits {
    pub campaign: FuzzCampaignLimits,
    pub max_fault_duration_ms: u64,
    pub max_output_bytes: u64,
    pub max_processes: u16,
    pub max_restarts: u16,
}

impl ExecutionLimits {
    pub fn validate(&self) -> Result<(), Error> {
        use reproit_core::model::Validate as _;

        self.campaign.validate()?;
        if !(1..=MAX_PROCESSES).contains(&self.max_processes)
            || !(1..=MAX_OUTPUT_BYTES).contains(&self.max_output_bytes)
            || !(1..=MAX_FAULT_DURATION_MS).contains(&self.max_fault_duration_ms)
            || self.max_restarts > MAX_RESTARTS
        {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The execution limits exceed the supported bounds.",
            ));
        }
        Ok(())
    }

    pub const fn case_duration(&self) -> Duration {
        Duration::from_secs(self.campaign.max_case_seconds)
    }
}

#[derive(Debug, Default)]
pub struct Usage {
    pub actions: u64,
    pub output_bytes: u64,
    pub payload_bytes: u64,
    pub restarts: u64,
}

impl Usage {
    pub fn reserve_action(&mut self, limits: &ExecutionLimits) -> Result<(), Error> {
        self.actions = self
            .actions
            .checked_add(1)
            .ok_or_else(|| bounds_error("The action count overflowed."))?;
        if self.actions > u64::from(limits.campaign.max_actions_per_case) {
            return Err(bounds_error("The case exceeded its action limit."));
        }
        Ok(())
    }

    pub fn reserve_payload(&mut self, bytes: u64, limits: &ExecutionLimits) -> Result<(), Error> {
        self.payload_bytes = self
            .payload_bytes
            .checked_add(bytes)
            .ok_or_else(|| bounds_error("The payload size overflowed."))?;
        if bytes > limits.campaign.max_payload_bytes
            || self.payload_bytes > limits.campaign.max_total_bytes
        {
            return Err(bounds_error("The case exceeded its payload limit."));
        }
        Ok(())
    }

    pub fn reserve_output(&mut self, bytes: u64, limits: &ExecutionLimits) -> Result<(), Error> {
        self.output_bytes = self
            .output_bytes
            .checked_add(bytes)
            .ok_or_else(|| bounds_error("The output size overflowed."))?;
        if self.output_bytes > limits.max_output_bytes {
            return Err(bounds_error("The case exceeded its output limit."));
        }
        Ok(())
    }

    pub fn reserve_restart(&mut self, limits: &ExecutionLimits) -> Result<(), Error> {
        self.restarts = self
            .restarts
            .checked_add(1)
            .ok_or_else(|| bounds_error("The restart count overflowed."))?;
        if self.restarts > u64::from(limits.max_restarts) {
            return Err(bounds_error("The case exceeded its restart limit."));
        }
        Ok(())
    }
}

fn bounds_error(message: &'static str) -> Error {
    Error::new(ErrorCode::Bounds, message)
}
