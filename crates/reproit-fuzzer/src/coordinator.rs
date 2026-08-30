use std::{io::Read, path::Path, str::FromStr, time::Duration as StandardDuration};

use reproit_cloud_api::{FuzzCampaignGrant, FuzzCaseAccepted};
use reproit_core::{
    canonical,
    identity::Timestamp,
    model::{FuzzCaseResult, FuzzCleanup, FuzzOutcome, FuzzResultFormat, Validate},
};
use reqwest::{StatusCode, Url, blocking::Client};
use serde::Deserialize;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    Error, ErrorCode,
    adapters::campaign::CampaignAdapter,
    campaign::{CampaignFile, TargetEnvironment},
    case_plan::CaseStore,
    context::FuzzContextIssuer,
    runner::{Cancellation, CaseRunner},
    seed::{FuzzEngine, SeededMutationalEngine},
};

const LAUNCH_FORMAT: &str = "reproit.fuzz-launch.v1";
const MAX_LAUNCH_BYTES: u64 = 32 * 1_024;
const MAX_CLOUD_RESPONSE_BYTES: u64 = 2 * 1_024 * 1_024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignLaunch {
    pub bearer_token: String,
    pub campaign_grant: FuzzCampaignGrant,
    pub cloud_origin: String,
    pub format: String,
    pub production_authorization: Option<String>,
    pub seed: u64,
}

impl CampaignLaunch {
    pub fn read(reader: impl Read) -> Result<Self, Error> {
        let mut bytes = Vec::new();
        reader.take(MAX_LAUNCH_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_LAUNCH_BYTES {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The campaign launch request exceeds its byte limit.",
            ));
        }
        let launch: Self = canonical::parse_strict(&bytes)?;
        if canonical::canonical_bytes(&launch)? != bytes
            || launch.format != LAUNCH_FORMAT
            || launch.bearer_token.is_empty()
            || launch.bearer_token.len() > 16_384
            || launch
                .production_authorization
                .as_ref()
                .is_some_and(|value| value.is_empty() || value.len() > 16_384)
        {
            return Err(Error::campaign("The campaign launch request is invalid."));
        }
        launch.campaign_grant.validate()?;
        Ok(launch)
    }
}

impl serde::Serialize for CampaignLaunch {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct as _;

        let mut state = serializer.serialize_struct("CampaignLaunch", 6)?;
        state.serialize_field("bearer_token", &self.bearer_token)?;
        state.serialize_field("campaign_grant", &self.campaign_grant)?;
        state.serialize_field("cloud_origin", &self.cloud_origin)?;
        state.serialize_field("format", &self.format)?;
        state.serialize_field("production_authorization", &self.production_authorization)?;
        state.serialize_field("seed", &self.seed)?;
        state.end()
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct CampaignRunSummary {
    pub cases_found: u64,
    pub cases_reported: u64,
}

pub trait CaseReporter {
    fn report(&mut self, result: &FuzzCaseResult) -> Result<FuzzCaseAccepted, Error>;
}

pub struct CloudCaseReporter {
    bearer_token: String,
    campaign_grant: FuzzCampaignGrant,
    client: Client,
    origin: Url,
}

impl CloudCaseReporter {
    pub fn new(launch: &CampaignLaunch) -> Result<Self, Error> {
        let origin = validate_cloud_origin(&launch.cloud_origin)?;
        let client = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(StandardDuration::from_secs(10))
            .timeout(StandardDuration::from_secs(30))
            .build()
            .map_err(|_| cloud_error())?;
        Ok(Self {
            bearer_token: launch.bearer_token.clone(),
            campaign_grant: launch.campaign_grant.clone(),
            client,
            origin,
        })
    }
}

impl CaseReporter for CloudCaseReporter {
    fn report(&mut self, result: &FuzzCaseResult) -> Result<FuzzCaseAccepted, Error> {
        if result.campaign_id != self.campaign_grant.campaign_id {
            return Err(Error::campaign("The result belongs to another campaign."));
        }
        result.validate()?;
        let path = format!(
            "/v1/fuzz-campaigns/{}/cases",
            self.campaign_grant.campaign_id
        );
        let response = self
            .client
            .post(self.origin.join(&path).map_err(|_| cloud_error())?)
            .bearer_auth(&self.bearer_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(canonical::canonical_bytes(result)?)
            .send()
            .map_err(|_| cloud_error())?;
        if response.status() != StatusCode::OK {
            return Err(cloud_error());
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_CLOUD_RESPONSE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| cloud_error())?;
        if bytes.len() as u64 > MAX_CLOUD_RESPONSE_BYTES {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The Cloud response exceeds its byte limit.",
            ));
        }
        let accepted: FuzzCaseAccepted = canonical::parse_strict(&bytes)?;
        if accepted.campaign_id != result.campaign_id || accepted.case_id != result.case_id {
            return Err(cloud_error());
        }
        Ok(accepted)
    }
}

pub fn run_campaign(
    workspace: &Path,
    campaign: CampaignFile,
    launch: &CampaignLaunch,
    reporter: &mut impl CaseReporter,
    cancellation: &Cancellation,
) -> Result<CampaignRunSummary, Error> {
    campaign.require_production_authorization(
        launch.production_authorization.is_some()
            || campaign.target_environment == TargetEnvironment::Test,
    )?;
    let prepared = campaign.prepare(workspace, launch.campaign_grant.campaign_id)?;
    if prepared.contract.project_id != launch.campaign_grant.project_id
        || prepared.contract.service_id != launch.campaign_grant.service_id
    {
        return Err(Error::campaign(
            "The campaign grant does not match the campaign scope.",
        ));
    }
    let corpus = CaseStore::load(workspace, &campaign)?;
    let case_bytes = prepared
        .seed_world_bytes
        .checked_add(corpus.total_bytes())
        .ok_or_else(|| Error::new(ErrorCode::Bounds, "The case byte count overflowed."))?;
    if case_bytes > prepared.limits.campaign.max_total_bytes {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The case seed and payloads exceed the campaign byte limit.",
        ));
    }
    let mut engine = SeededMutationalEngine::new(prepared.clone(), corpus.clone(), launch.seed)?;
    let adapter = CampaignAdapter::new(
        workspace,
        campaign,
        corpus,
        launch.campaign_grant.campaign_id,
    )?;
    let mut runner = CaseRunner::new(adapter, prepared);
    let mut summary = CampaignRunSummary {
        cases_found: 0,
        cases_reported: 0,
    };

    while !cancellation.is_cancelled() {
        let Some(plan) = engine.next_case()? else {
            break;
        };
        runner.adapter_mut().sync_corpus(engine.corpus())?;
        let now = current_timestamp()?;
        let issuer = FuzzContextIssuer::new(launch.campaign_grant.clone(), &now)?;
        let context = issuer.issue(
            plan.case_id,
            case_expiry(&now, &launch.campaign_grant)?,
            &now,
        )?;
        runner.adapter_mut().set_context(Some(context));
        let result = match runner.run_case(&plan, cancellation) {
            Ok(result) => result,
            Err(error) if error.code == ErrorCode::Cancelled => break,
            Err(error) if error.code != ErrorCode::Cleanup => incomplete_result(&plan),
            Err(error) => return Err(error),
        };
        let result = if result.outcome == FuzzOutcome::Found {
            let minimized = engine.minimize(&plan, &result)?;
            let replay = match runner.run_case(&minimized, cancellation) {
                Ok(replay) => replay,
                Err(error) if error.code == ErrorCode::Cancelled => break,
                Err(error) => return Err(error),
            };
            if replay.outcome == FuzzOutcome::Found && replay.signals == result.signals {
                replay
            } else {
                unstable_result(&plan, result)
            }
        } else {
            result
        };
        reporter.report(&result)?;
        engine.record_result(&result)?;
        summary.cases_reported += 1;
        summary.cases_found += u64::from(result.outcome == FuzzOutcome::Found);
    }
    Ok(summary)
}

fn unstable_result(
    plan: &reproit_core::model::FuzzCasePlan,
    mut original: FuzzCaseResult,
) -> FuzzCaseResult {
    original.outcome = FuzzOutcome::Unstable;
    original.plan_digest = plan.plan_digest;
    original
}

fn incomplete_result(plan: &reproit_core::model::FuzzCasePlan) -> FuzzCaseResult {
    FuzzCaseResult {
        campaign_id: plan.campaign_id,
        capture_ids: Vec::new(),
        case_id: plan.case_id,
        cleanup: FuzzCleanup::Complete,
        format: FuzzResultFormat::V1,
        outcome: FuzzOutcome::Incomplete,
        plan_digest: plan.plan_digest,
        root_service: None,
        signals: Vec::new(),
    }
}

fn current_timestamp() -> Result<Timestamp, Error> {
    format_timestamp(OffsetDateTime::now_utc())
}

fn case_expiry(now: &Timestamp, grant: &FuzzCampaignGrant) -> Result<Timestamp, Error> {
    let now_value = OffsetDateTime::parse(now.as_str(), &Rfc3339)
        .map_err(|_| Error::new(ErrorCode::Protocol, "The current time is invalid."))?;
    let proposed = format_timestamp(
        now_value
            .checked_add(Duration::minutes(5))
            .ok_or_else(|| Error::new(ErrorCode::Bounds, "The context expiry overflowed."))?,
    )?;
    Ok(if proposed > grant.expires_at {
        grant.expires_at.clone()
    } else {
        proposed
    })
}

fn format_timestamp(value: OffsetDateTime) -> Result<Timestamp, Error> {
    let seconds = value.unix_timestamp();
    let milliseconds = value.millisecond();
    let whole = OffsetDateTime::from_unix_timestamp(seconds)
        .map_err(|_| Error::new(ErrorCode::Protocol, "The current time is invalid."))?;
    let base = whole
        .format(&Rfc3339)
        .map_err(|_| Error::new(ErrorCode::Protocol, "The current time is invalid."))?;
    let base = base
        .strip_suffix('Z')
        .ok_or_else(|| Error::new(ErrorCode::Protocol, "The current time is invalid."))?;
    Timestamp::from_str(&format!("{base}.{milliseconds:03}Z")).map_err(Into::into)
}

fn validate_cloud_origin(value: &str) -> Result<Url, Error> {
    let origin = Url::parse(value).map_err(|_| cloud_error())?;
    if origin.scheme() != "https"
        || origin.host_str().is_none()
        || !origin.username().is_empty()
        || origin.password().is_some()
        || origin.query().is_some()
        || origin.fragment().is_some()
        || origin.path() != "/"
    {
        return Err(cloud_error());
    }
    Ok(origin)
}

fn cloud_error() -> Error {
    Error::new(ErrorCode::Protocol, "The Cloud campaign operation failed.")
}
