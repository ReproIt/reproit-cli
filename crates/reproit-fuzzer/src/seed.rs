use std::{collections::BTreeSet, str::FromStr};

use reproit_core::{
    canonical,
    identity::{Digest, FuzzCaseId},
    model::{
        FuzzAction, FuzzCasePlan, FuzzCasePlanFormat, FuzzCaseResult, Validate, fuzz_plan_digest,
    },
};
use uuid::Uuid;

use crate::{
    Error, ErrorCode,
    campaign::{FaultPolicy, PreparedCampaign, Workload},
    case_plan::CaseStore,
    minimize::minimize_case,
};

pub trait FuzzEngine {
    fn validate(&self, campaign: &reproit_core::model::FuzzCampaign) -> Result<(), Error>;

    fn next_case(&mut self) -> Result<Option<FuzzCasePlan>, Error>;

    fn record_result(&mut self, result: &FuzzCaseResult) -> Result<(), Error>;

    fn minimize(&self, case: &FuzzCasePlan, result: &FuzzCaseResult)
    -> Result<FuzzCasePlan, Error>;
}

pub struct SeededMutationalEngine {
    campaign: PreparedCampaign,
    case_index: u64,
    corpus: CaseStore,
    random: DeterministicRandom,
    retained_action_paths: BTreeSet<Digest>,
    retained_failures: BTreeSet<Digest>,
}

impl SeededMutationalEngine {
    pub fn new(
        campaign: PreparedCampaign,
        mut corpus: CaseStore,
        seed: u64,
    ) -> Result<Self, Error> {
        campaign.contract.validate()?;
        corpus.insert(Vec::new(), campaign.limits.campaign.max_payload_bytes)?;
        let case_bytes = campaign
            .seed_world_bytes
            .checked_add(corpus.total_bytes())
            .ok_or_else(|| Error::new(ErrorCode::Bounds, "The case byte count overflowed."))?;
        if case_bytes > campaign.limits.campaign.max_total_bytes {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The seed World and corpus exceed the campaign byte limit.",
            ));
        }
        Ok(Self {
            campaign,
            case_index: 0,
            corpus,
            random: DeterministicRandom::new(seed),
            retained_action_paths: BTreeSet::new(),
            retained_failures: BTreeSet::new(),
        })
    }

    pub fn retained_cases(&self) -> usize {
        self.retained_action_paths.len()
    }

    pub fn corpus(&self) -> &CaseStore {
        &self.corpus
    }

    fn build_actions(&mut self) -> Result<Vec<FuzzAction>, Error> {
        let mut actions = Vec::new();
        let workloads = self.campaign.file.workload.clone();
        for workload in &workloads {
            match workload {
                Workload::Http {
                    body_template,
                    method,
                    path,
                    target,
                } => {
                    let base_digest = body_template
                        .as_ref()
                        .and_then(|path| self.corpus.digest_for_path(path))
                        .unwrap_or_else(|| Digest::of(&[]));
                    let body_digest = self.mutated_payload_digest(base_digest)?;
                    actions.push(FuzzAction::SendHttp {
                        body_digest,
                        method: method.clone(),
                        path: path.clone(),
                        sequence: 0,
                        target: target.clone(),
                    });
                }
                Workload::Queue {
                    payload_template,
                    queue,
                    target,
                } => {
                    let base_digest = payload_template
                        .as_ref()
                        .and_then(|path| self.corpus.digest_for_path(path))
                        .unwrap_or_else(|| Digest::of(&[]));
                    let payload_digest = self.mutated_payload_digest(base_digest)?;
                    actions.push(FuzzAction::SendQueue {
                        payload_digest,
                        queue: queue.clone(),
                        sequence: 0,
                        target: target.clone(),
                    });
                }
            }
        }
        if let Some(policy) = self.random_choice_fault().cloned() {
            actions.push(action_from_policy(&policy, &mut self.random));
        }
        self.random.shuffle(&mut actions);
        for (sequence, action) in actions.iter_mut().enumerate() {
            set_sequence(
                action,
                u16::try_from(sequence)
                    .map_err(|_| Error::new(ErrorCode::Bounds, "The case has too many actions."))?,
            );
        }
        Ok(actions)
    }

    fn mutated_payload_digest(&mut self, fallback: Digest) -> Result<Digest, Error> {
        let Some(original) = self.corpus.get(fallback) else {
            return Ok(fallback);
        };
        let mut bytes = original.to_vec();
        if !bytes.is_empty() {
            let index = self.random.index(bytes.len());
            bytes[index] ^= 1_u8 << (self.random.next_u64() % 8);
        }
        self.corpus
            .insert(bytes, self.campaign.limits.campaign.max_payload_bytes)
    }

    fn random_choice_fault(&mut self) -> Option<&FaultPolicy> {
        let policies = &self.campaign.file.fault_policy;
        if policies.is_empty() {
            None
        } else {
            Some(&policies[self.random.index(policies.len())])
        }
    }
}

impl FuzzEngine for SeededMutationalEngine {
    fn validate(&self, campaign: &reproit_core::model::FuzzCampaign) -> Result<(), Error> {
        campaign.validate()?;
        if campaign != &self.campaign.contract {
            return Err(Error::new(
                ErrorCode::Campaign,
                "The engine campaign does not match its configuration.",
            ));
        }
        Ok(())
    }

    fn next_case(&mut self) -> Result<Option<FuzzCasePlan>, Error> {
        if self.case_index >= self.campaign.limits.campaign.max_cases {
            return Ok(None);
        }
        let seed = self.random.next_u64() & 0x1f_ffff_ffff_ffff;
        let mut plan = FuzzCasePlan {
            actions: self.build_actions()?,
            algorithm_version: 1,
            campaign_id: self.campaign.contract.campaign_id,
            case_id: deterministic_case_id(
                self.campaign.contract.campaign_id.as_uuid(),
                self.case_index,
            )?,
            format: FuzzCasePlanFormat::V1,
            plan_digest: Digest::of(b"pending"),
            seed,
            world_digest: self.campaign.contract.seed_world_digest,
        };
        plan.plan_digest = fuzz_plan_digest(&plan)?;
        plan.validate()?;
        self.case_index += 1;
        Ok(Some(plan))
    }

    fn record_result(&mut self, result: &FuzzCaseResult) -> Result<(), Error> {
        result.validate()?;
        if result.campaign_id != self.campaign.contract.campaign_id {
            return Err(Error::new(
                ErrorCode::Campaign,
                "The result belongs to another campaign.",
            ));
        }
        let action_path = result.plan_digest;
        let fingerprint = canonical::digest(&result.signals)?;
        self.retained_failures.insert(fingerprint);
        self.retained_action_paths.insert(action_path);
        Ok(())
    }

    fn minimize(
        &self,
        case: &FuzzCasePlan,
        result: &FuzzCaseResult,
    ) -> Result<FuzzCasePlan, Error> {
        minimize_case(case, result)
    }
}

#[derive(Debug, Clone)]
struct DeterministicRandom {
    state: u64,
}

impl DeterministicRandom {
    const fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut value = self.state;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.state = value;
        value
    }

    fn index(&mut self, length: usize) -> usize {
        usize::try_from(self.next_u64() % u64::try_from(length).unwrap_or(1)).unwrap_or(0)
    }

    fn shuffle<T>(&mut self, values: &mut [T]) {
        for index in (1..values.len()).rev() {
            let other = self.index(index + 1);
            values.swap(index, other);
        }
    }
}

fn action_from_policy(policy: &FaultPolicy, random: &mut DeterministicRandom) -> FuzzAction {
    match policy {
        FaultPolicy::HttpDelay { maximum_ms, target } => FuzzAction::HttpDelay {
            delay_ms: bounded_nonzero(random, *maximum_ms),
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::HttpDrop { target } => FuzzAction::HttpDrop {
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::HttpDuplicate {
            maximum_count,
            target,
        } => FuzzAction::HttpDuplicate {
            count: u16::try_from(bounded_nonzero(random, u64::from(*maximum_count - 1)) + 1)
                .unwrap_or(*maximum_count),
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::HttpError { status, target } => FuzzAction::HttpError {
            sequence: 0,
            status: *status,
            target: target.clone(),
        },
        FaultPolicy::QueueDrop { queue, target } => FuzzAction::QueueDrop {
            queue: queue.clone(),
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::QueueDuplicate {
            maximum_count,
            queue,
            target,
        } => FuzzAction::QueueDuplicate {
            count: u16::try_from(bounded_nonzero(random, u64::from(*maximum_count - 1)) + 1)
                .unwrap_or(*maximum_count),
            queue: queue.clone(),
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::ProcessPause { maximum_ms, target } => FuzzAction::ProcessPause {
            duration_ms: bounded_nonzero(random, *maximum_ms),
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::ProcessRestart { target } => FuzzAction::ProcessRestart {
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::ProcessTerminate { target } => FuzzAction::ProcessTerminate {
            sequence: 0,
            target: target.clone(),
        },
    }
}

fn bounded_nonzero(random: &mut DeterministicRandom, maximum: u64) -> u64 {
    1 + random.next_u64() % maximum
}

fn set_sequence(action: &mut FuzzAction, value: u16) {
    match action {
        FuzzAction::SendHttp { sequence, .. }
        | FuzzAction::SendQueue { sequence, .. }
        | FuzzAction::HttpDelay { sequence, .. }
        | FuzzAction::HttpDrop { sequence, .. }
        | FuzzAction::HttpDuplicate { sequence, .. }
        | FuzzAction::HttpError { sequence, .. }
        | FuzzAction::QueueDrop { sequence, .. }
        | FuzzAction::QueueDuplicate { sequence, .. }
        | FuzzAction::ProcessPause { sequence, .. }
        | FuzzAction::ProcessResume { sequence, .. }
        | FuzzAction::ProcessRestart { sequence, .. }
        | FuzzAction::ProcessTerminate { sequence, .. } => *sequence = value,
    }
}

fn deterministic_case_id(campaign_id: &Uuid, case_index: u64) -> Result<FuzzCaseId, Error> {
    let mut bytes = *campaign_id.as_bytes();
    for (target, source) in bytes[8..].iter_mut().zip(case_index.to_be_bytes()) {
        *target ^= source;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    FuzzCaseId::from_str(&format!("case_{}", Uuid::from_bytes(bytes)))
        .map_err(|_| Error::new(ErrorCode::Protocol, "The case ID is invalid."))
}
