use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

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
    plan_payloads: BTreeMap<Digest, Vec<Digest>>,
    payload_scores: BTreeMap<Digest, u64>,
    retained_action_paths: BTreeSet<Digest>,
    retained_failures: BTreeSet<Digest>,
    single_fault_found: bool,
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
            plan_payloads: BTreeMap::new(),
            payload_scores: BTreeMap::new(),
            retained_action_paths: BTreeSet::new(),
            retained_failures: BTreeSet::new(),
            single_fault_found: false,
        })
    }

    pub fn retained_cases(&self) -> usize {
        self.retained_action_paths.len()
    }

    pub fn unique_failures(&self) -> usize {
        self.retained_failures.len()
    }

    pub fn corpus(&self) -> CaseStore {
        self.corpus.clone()
    }

    fn build_actions(&mut self) -> Result<Vec<FuzzAction>, Error> {
        let mut actions = Vec::new();
        let workloads = self.campaign.file.workload.clone();
        let maximum_actions = usize::from(self.campaign.limits.campaign.max_actions_per_case);
        let fault_count = if self.campaign.file.fault_policy.is_empty() {
            0
        } else if self.single_fault_found && self.campaign.file.fault_policy.len() > 1 {
            2
        } else {
            1
        };
        let workload_limit = maximum_actions.saturating_sub(fault_count);
        let mut payloads = Vec::new();
        for workload in workloads.iter().take(workload_limit) {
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
                    let body_digest = self.payload_for_case(base_digest)?;
                    payloads.push(body_digest);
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
                    let payload_digest = self.payload_for_case(base_digest)?;
                    payloads.push(payload_digest);
                    actions.push(FuzzAction::SendQueue {
                        payload_digest,
                        queue: queue.clone(),
                        sequence: 0,
                        target: target.clone(),
                    });
                }
            }
        }
        for policy in self.selected_faults(fault_count) {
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
        let base = self.choose_base_digest(fallback);
        let Some(original) = self.corpus.get(base) else {
            return Ok(fallback);
        };
        let mut bytes = original.to_vec();
        if bytes.is_empty() && self.corpus.dictionary().is_empty() {
            return Ok(base);
        }
        match self.random.next_u64() % 7 {
            0 if !bytes.is_empty() => {
                let index = self.random.index(bytes.len());
                bytes[index] ^= 1_u8 << (self.random.next_u64() % 8);
            }
            1 if !bytes.is_empty() => {
                let index = self.random.index(bytes.len());
                bytes[index] = self.random_byte();
            }
            2 => {
                let index = self.random.index(bytes.len().saturating_add(1));
                bytes.insert(index, self.random_byte());
            }
            3 if !bytes.is_empty() => {
                bytes.remove(self.random.index(bytes.len()));
            }
            4 if bytes.len() > 1 => {
                let start = self.random.index(bytes.len());
                let end = start + self.random.index(bytes.len() - start) + 1;
                let chunk = bytes[start..end].to_vec();
                bytes.splice(end..end, chunk);
            }
            5 if !self.corpus.dictionary().is_empty() => {
                let digest =
                    self.corpus.dictionary()[self.random.index(self.corpus.dictionary().len())];
                if let Some(token) = self.corpus.get(digest) {
                    let index = self.random.index(bytes.len().saturating_add(1));
                    bytes.splice(index..index, token.iter().copied());
                }
            }
            _ if bytes.is_empty() => bytes.push(self.random_byte()),
            _ => self.random.shuffle(&mut bytes),
        }
        self.corpus
            .insert(bytes, self.campaign.limits.campaign.max_payload_bytes)
    }

    fn payload_for_case(&mut self, fallback: Digest) -> Result<Digest, Error> {
        if self.case_index == 0 {
            return Ok(fallback);
        }
        self.mutated_payload_digest(fallback)
    }

    fn random_byte(&mut self) -> u8 {
        self.random.next_u64().to_le_bytes()[0]
    }

    fn choose_base_digest(&mut self, fallback: Digest) -> Digest {
        let digests = self
            .corpus
            .digests()
            .filter(|digest| {
                self.corpus
                    .get(*digest)
                    .is_some_and(|bytes| !bytes.is_empty())
            })
            .collect::<Vec<_>>();
        if digests.is_empty() || !self.random.next_u64().is_multiple_of(4) {
            return fallback;
        }
        let total_score = digests
            .iter()
            .map(|digest| self.payload_scores.get(digest).copied().unwrap_or(1))
            .sum::<u64>();
        let mut selected = self.random.next_u64() % total_score.max(1);
        for digest in digests {
            let score = self.payload_scores.get(&digest).copied().unwrap_or(1);
            if selected < score {
                return digest;
            }
            selected -= score;
        }
        fallback
    }

    fn selected_faults(&mut self, count: usize) -> Vec<FaultPolicy> {
        let policies = &self.campaign.file.fault_policy;
        if count == 0 || policies.is_empty() {
            return Vec::new();
        }
        let first = self.random.index(policies.len());
        let mut selected = vec![policies[first].clone()];
        if count > 1 {
            let mut second = self.random.index(policies.len());
            if policies.len() > 1 {
                while second == first {
                    second = self.random.index(policies.len());
                }
            }
            selected.push(policies[second].clone());
        }
        selected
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
        let payloads = plan
            .actions
            .iter()
            .filter_map(|action| match action {
                FuzzAction::SendHttp { body_digest, .. } => Some(*body_digest),
                FuzzAction::SendQueue { payload_digest, .. } => Some(*payload_digest),
                _ => None,
            })
            .collect();
        self.plan_payloads.insert(plan.plan_digest, payloads);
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
        if result.outcome == reproit_core::model::FuzzOutcome::Found {
            let action_path = result.plan_digest;
            let fingerprint = canonical::digest(&result.signals)?;
            let is_new_failure = self.retained_failures.insert(fingerprint);
            self.retained_action_paths.insert(action_path);
            self.single_fault_found |= !result.signals.is_empty();
            if is_new_failure && let Some(payloads) = self.plan_payloads.get(&result.plan_digest) {
                for payload in payloads {
                    *self.payload_scores.entry(*payload).or_default() += 1;
                }
            }
        }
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
        FaultPolicy::HttpReset { target } => FuzzAction::HttpReset {
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::HttpPartial {
            maximum_bytes,
            target,
        } => FuzzAction::HttpPartial {
            maximum_bytes: bounded_nonzero(random, *maximum_bytes),
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::HttpTruncate {
            maximum_bytes,
            target,
        } => FuzzAction::HttpTruncate {
            maximum_bytes: bounded_nonzero(random, *maximum_bytes),
            sequence: 0,
            target: target.clone(),
        },
        FaultPolicy::HttpTimeout { maximum_ms, target } => FuzzAction::HttpTimeout {
            maximum_ms: bounded_nonzero(random, *maximum_ms),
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
        FaultPolicy::QueueReorder { queue, target } => FuzzAction::QueueReorder {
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
