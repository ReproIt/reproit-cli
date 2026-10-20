use std::{
    collections::BTreeSet,
    fs,
    io::Read as _,
    net::{IpAddr, SocketAddr},
    path::{Component, Path, PathBuf},
    str::FromStr,
};

use reproit_cloud_api::{FuzzCampaignCreate, FuzzCampaignCreateFormat};
use reproit_core::{
    canonical,
    identity::{Digest, FuzzCampaignId, ProjectId, ServiceId},
    model::{FuzzCampaign, FuzzCampaignFormat, FuzzCampaignLimits, Validate},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{
    Error,
    limits::{
        ExecutionLimits, MAX_FAULT_DURATION_MS, MAX_OUTPUT_BYTES, MAX_PROCESSES, MAX_RESTARTS,
    },
    search::SearchConfig,
};

const CAMPAIGN_FORMAT: &str = "reproit.fuzz-campaign.v1";

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TargetEnvironment {
    #[default]
    Test,
    Production,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignFileLimits {
    pub max_actions_per_case: u16,
    pub max_actions_per_second: u16,
    pub max_case_seconds: u64,
    pub max_cases: u64,
    pub max_concurrency: u16,
    #[serde(default = "default_max_fault_duration_ms")]
    pub max_fault_duration_ms: u64,
    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: u64,
    pub max_payload_bytes: u64,
    #[serde(default = "default_max_processes")]
    pub max_processes: u16,
    #[serde(default = "default_max_restarts")]
    pub max_restarts: u16,
    pub max_total_bytes: u64,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceTarget {
    pub arguments: Vec<String>,
    #[serde(default)]
    pub container_port: Option<u16>,
    #[serde(default)]
    pub image: Option<String>,
    pub listen: SocketAddr,
    pub name: String,
    #[serde(default)]
    pub program: PathBuf,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OciRuntime {
    Docker,
    Podman,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignTarget {
    #[serde(default)]
    pub kubernetes_namespace: Option<String>,
    #[serde(default)]
    pub oci_runtime: Option<OciRuntime>,
    pub seed_world: PathBuf,
    #[serde(rename = "service")]
    pub services: Vec<ServiceTarget>,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Workload {
    Http {
        body_template: Option<PathBuf>,
        method: String,
        path: String,
        target: String,
    },
    Queue {
        payload_template: Option<PathBuf>,
        queue: String,
        target: String,
    },
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum FaultPolicy {
    HttpDelay {
        maximum_ms: u64,
        target: String,
    },
    HttpDrop {
        target: String,
    },
    HttpReset {
        target: String,
    },
    HttpPartial {
        maximum_bytes: u64,
        target: String,
    },
    HttpTruncate {
        maximum_bytes: u64,
        target: String,
    },
    HttpTimeout {
        maximum_ms: u64,
        target: String,
    },
    HttpDuplicate {
        maximum_count: u16,
        target: String,
    },
    HttpError {
        status: u16,
        target: String,
    },
    QueueDrop {
        queue: String,
        target: String,
    },
    QueueDuplicate {
        maximum_count: u16,
        queue: String,
        target: String,
    },
    QueueReorder {
        queue: String,
        target: String,
    },
    ProcessPause {
        maximum_ms: u64,
        target: String,
    },
    ProcessRestart {
        target: String,
    },
    ProcessTerminate {
        target: String,
    },
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum OraclePolicy {
    ProcessFailure,
    RequestTimeout,
    HttpStatus { status: u16 },
    InvalidHttpResponse,
    DuplicateSideEffect { signal: String },
    Invariant { signal: String },
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignFile {
    pub adapter: String,
    pub fault_policy: Vec<FaultPolicy>,
    pub format: String,
    pub limits: CampaignFileLimits,
    pub name: String,
    pub oracle: Vec<OraclePolicy>,
    pub project_id: String,
    #[serde(default)]
    pub search: SearchConfig,
    pub service_id: String,
    pub target: CampaignTarget,
    #[serde(default)]
    pub target_environment: TargetEnvironment,
    pub workload: Vec<Workload>,
}

#[derive(Debug, Clone)]
pub struct PreparedCampaign {
    pub contract: FuzzCampaign,
    pub file: CampaignFile,
    pub limits: ExecutionLimits,
    pub seed_world_bytes: u64,
}

#[derive(Serialize)]
struct SeedWorldManifest {
    entries: Vec<SeedWorldEntry>,
    total_bytes: u64,
}

#[derive(Serialize)]
struct SeedWorldEntry {
    digest: Option<Digest>,
    kind: SeedWorldEntryKind,
    path: String,
    size_bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum SeedWorldEntryKind {
    Directory,
    File,
}

impl CampaignFile {
    pub fn parse(text: &str) -> Result<Self, Error> {
        let campaign: Self = toml::from_str(text)
            .map_err(|_| Error::campaign("The campaign file is not valid TOML."))?;
        campaign.validate()?;
        Ok(campaign)
    }

    pub fn prepare(
        &self,
        workspace: &Path,
        campaign_id: FuzzCampaignId,
    ) -> Result<PreparedCampaign, Error> {
        self.validate()?;
        let limits = self.execution_limits();
        let seed_world = self.seed_world_manifest(workspace)?;
        let contract = FuzzCampaign {
            adapter: self.adapter.clone(),
            campaign_id,
            fault_policy_digest: canonical::digest(&self.fault_policy)?,
            format: FuzzCampaignFormat::V1,
            limits: limits.campaign.clone(),
            name: self.name.clone(),
            oracle_digest: canonical::digest(&self.oracle)?,
            project_id: ProjectId::from_str(&self.project_id)
                .map_err(|_| Error::campaign("The project ID is invalid."))?,
            seed_world_digest: self.target_digest(&seed_world)?,
            service_id: ServiceId::from_str(&self.service_id)
                .map_err(|_| Error::campaign("The service ID is invalid."))?,
            workload_digest: canonical::digest(&self.workload)?,
        };
        contract.validate()?;
        Ok(PreparedCampaign {
            contract,
            file: self.clone(),
            limits,
            seed_world_bytes: seed_world.total_bytes,
        })
    }

    pub fn create_request(&self, workspace: &Path) -> Result<FuzzCampaignCreate, Error> {
        self.validate()?;
        let seed_world = self.seed_world_manifest(workspace)?;
        let request = FuzzCampaignCreate {
            adapter: self.adapter.clone(),
            fault_policy_digest: canonical::digest(&self.fault_policy)?,
            format: FuzzCampaignCreateFormat::V1,
            limits: self.execution_limits().campaign,
            name: self.name.clone(),
            oracle_digest: canonical::digest(&self.oracle)?,
            project_id: ProjectId::from_str(&self.project_id)
                .map_err(|_| Error::campaign("The project ID is invalid."))?,
            seed_world_digest: self.target_digest(&seed_world)?,
            service_id: ServiceId::from_str(&self.service_id)
                .map_err(|_| Error::campaign("The service ID is invalid."))?,
            workload_digest: canonical::digest(&self.workload)?,
        };
        request.validate()?;
        Ok(request)
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.format != CAMPAIGN_FORMAT
            || !valid_component(&self.adapter)
            || !valid_name(&self.name)
            || self.workload.is_empty()
            || self.workload.len() > 256
            || self.fault_policy.len() > 256
            || self.oracle.is_empty()
            || self.oracle.len() > 64
            || self.target.services.is_empty()
        {
            return Err(Error::campaign("The campaign structure is invalid."));
        }
        self.execution_limits().validate()?;
        self.search.validate()?;
        validate_relative_path(&self.target.seed_world)?;
        let services = self.validate_services()?;
        self.validate_workloads(&services)?;
        self.validate_faults(&services)?;
        self.validate_oracles()?;
        ProjectId::from_str(&self.project_id)
            .map_err(|_| Error::campaign("The project ID is invalid."))?;
        ServiceId::from_str(&self.service_id)
            .map_err(|_| Error::campaign("The service ID is invalid."))?;
        Ok(())
    }

    fn target_digest(&self, seed_world: &SeedWorldManifest) -> Result<Digest, Error> {
        #[derive(Serialize)]
        struct TargetDigestMaterial<'a> {
            seed_world: &'a SeedWorldManifest,
            target: &'a CampaignTarget,
            target_environment: TargetEnvironment,
        }

        canonical::digest(&TargetDigestMaterial {
            seed_world,
            target: &self.target,
            target_environment: self.target_environment,
        })
        .map_err(Into::into)
    }

    fn seed_world_manifest(&self, workspace: &Path) -> Result<SeedWorldManifest, Error> {
        let workspace = workspace.canonicalize()?;
        let source = workspace.join(&self.target.seed_world);
        if fs::symlink_metadata(&source)?.file_type().is_symlink() {
            return Err(Error::campaign("The seed World cannot be a symbolic link."));
        }
        let source = source.canonicalize()?;
        if !source.starts_with(&workspace) || !source.is_dir() {
            return Err(Error::campaign(
                "The seed World must be a directory in the campaign workspace.",
            ));
        }
        let mut entries = Vec::new();
        let mut pending = vec![source.clone()];
        let mut total_bytes = 0_u64;
        while let Some(directory) = pending.pop() {
            let mut children = fs::read_dir(&directory)?.collect::<Result<Vec<_>, _>>()?;
            children.sort_by_key(fs::DirEntry::file_name);
            for child in children {
                if entries.len() >= 65_536 {
                    return Err(Error::new(
                        crate::ErrorCode::Bounds,
                        "The seed World has too many entries.",
                    ));
                }
                let metadata = fs::symlink_metadata(child.path())?;
                if metadata.file_type().is_symlink() {
                    return Err(Error::campaign("The seed World contains a symbolic link."));
                }
                let path = portable_relative_path(&source, &child.path())?;
                if metadata.is_dir() {
                    entries.push(SeedWorldEntry {
                        digest: None,
                        kind: SeedWorldEntryKind::Directory,
                        path,
                        size_bytes: 0,
                    });
                    pending.push(child.path());
                } else if metadata.is_file() {
                    let size_bytes = metadata.len();
                    total_bytes = total_bytes.checked_add(size_bytes).ok_or_else(|| {
                        Error::new(crate::ErrorCode::Bounds, "The seed World size overflowed.")
                    })?;
                    if total_bytes > self.limits.max_total_bytes {
                        return Err(Error::new(
                            crate::ErrorCode::Bounds,
                            "The seed World exceeds the campaign byte limit.",
                        ));
                    }
                    entries.push(SeedWorldEntry {
                        digest: Some(digest_file(&child.path())?),
                        kind: SeedWorldEntryKind::File,
                        path,
                        size_bytes,
                    });
                } else {
                    return Err(Error::campaign(
                        "The seed World contains an unsupported file type.",
                    ));
                }
            }
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(SeedWorldManifest {
            entries,
            total_bytes,
        })
    }

    pub(crate) fn require_empty_seed_world(&self, workspace: &Path) -> Result<(), Error> {
        if self.seed_world_manifest(workspace)?.entries.is_empty() {
            Ok(())
        } else {
            Err(Error::campaign(
                "The Kubernetes seed World must be empty because each immutable image defines its initial filesystem.",
            ))
        }
    }

    pub fn require_production_authorization(&self, authorized: bool) -> Result<(), Error> {
        if self.target_environment == TargetEnvironment::Production && !authorized {
            return Err(Error::campaign(
                "Production targeting requires a separate authorization capability.",
            ));
        }
        Ok(())
    }

    pub fn execution_limits(&self) -> ExecutionLimits {
        ExecutionLimits {
            campaign: FuzzCampaignLimits {
                max_actions_per_case: self.limits.max_actions_per_case,
                max_actions_per_second: self.limits.max_actions_per_second,
                max_case_seconds: self.limits.max_case_seconds,
                max_cases: self.limits.max_cases,
                max_concurrency: self.limits.max_concurrency,
                max_payload_bytes: self.limits.max_payload_bytes,
                max_total_bytes: self.limits.max_total_bytes,
            },
            max_fault_duration_ms: self.limits.max_fault_duration_ms,
            max_output_bytes: self.limits.max_output_bytes,
            max_processes: self.limits.max_processes,
            max_restarts: self.limits.max_restarts,
        }
    }

    fn validate_services(&self) -> Result<BTreeSet<&str>, Error> {
        if self.target.services.len() > usize::from(self.limits.max_processes) {
            return Err(Error::campaign("The campaign exceeds its process limit."));
        }
        let mut services = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        for service in &self.target.services {
            if !valid_component(&service.name)
                || !services.insert(service.name.as_str())
                || !addresses.insert(service.listen)
                || !service.listen.ip().is_loopback()
                || service.arguments.len() > 128
                || service.arguments.iter().any(|value| {
                    value.is_empty() || value.len() > 4_096 || value.contains(['\0', '\n', '\r'])
                })
            {
                return Err(Error::campaign("A service target is invalid."));
            }
            match self.adapter.as_str() {
                "native-process"
                    if service.image.is_none()
                        && service.container_port.is_none()
                        && self.target.oci_runtime.is_none()
                        && self.target.kubernetes_namespace.is_none()
                        && !service.program.as_os_str().is_empty()
                        && !is_shell_program(&service.program) =>
                {
                    validate_relative_path(&service.program)?;
                }
                "oci"
                    if service.program.as_os_str().is_empty()
                        && valid_image(service.image.as_deref())
                        && service.container_port.is_some_and(|port| port > 0)
                        && self.target.oci_runtime.is_some()
                        && self.target.kubernetes_namespace.is_none() => {}
                "kubernetes"
                    if service.program.as_os_str().is_empty()
                        && valid_kubernetes_service(&service.name)
                        && valid_image(service.image.as_deref())
                        && service.container_port.is_some_and(|port| port > 0)
                        && self.target.oci_runtime.is_none()
                        && self
                            .target
                            .kubernetes_namespace
                            .as_deref()
                            .is_some_and(valid_kubernetes_prefix) => {}
                _ => {
                    return Err(Error::campaign(
                        "A service target does not match its adapter.",
                    ));
                }
            }
        }
        Ok(services)
    }

    fn validate_workloads(&self, services: &BTreeSet<&str>) -> Result<(), Error> {
        for workload in &self.workload {
            match workload {
                Workload::Http {
                    body_template,
                    method,
                    path,
                    target,
                } => {
                    if !services.contains(target.as_str())
                        || !valid_http_method(method)
                        || !valid_http_path(path)
                    {
                        return Err(Error::campaign("An HTTP workload is invalid."));
                    }
                    if let Some(body_template) = body_template {
                        validate_relative_path(body_template)?;
                    }
                }
                Workload::Queue {
                    payload_template,
                    queue,
                    target,
                } => {
                    if !services.contains(target.as_str()) || !valid_component(queue) {
                        return Err(Error::campaign("A queue workload is invalid."));
                    }
                    if let Some(payload_template) = payload_template {
                        validate_relative_path(payload_template)?;
                    }
                }
            }
        }
        Ok(())
    }

    // Keep the fault policy validation together with the service allowlist checks.
    #[allow(clippy::too_many_lines)]
    fn validate_faults(&self, services: &BTreeSet<&str>) -> Result<(), Error> {
        for fault in &self.fault_policy {
            if self.adapter == "kubernetes" && matches!(fault, FaultPolicy::ProcessPause { .. }) {
                return Err(Error::campaign(
                    "The Kubernetes adapter does not support process pause.",
                ));
            }
            let target = match fault {
                FaultPolicy::HttpDelay { maximum_ms, target }
                | FaultPolicy::ProcessPause { maximum_ms, target } => {
                    if *maximum_ms == 0 || *maximum_ms > self.limits.max_fault_duration_ms {
                        return Err(Error::campaign("A fault duration is invalid."));
                    }
                    target
                }
                FaultPolicy::HttpTimeout { maximum_ms, target } => {
                    if *maximum_ms == 0 || *maximum_ms > self.limits.max_fault_duration_ms {
                        return Err(Error::campaign("A timeout fault is invalid."));
                    }
                    target
                }
                FaultPolicy::HttpTruncate {
                    maximum_bytes,
                    target,
                } => {
                    if *maximum_bytes == 0 || *maximum_bytes > self.limits.max_payload_bytes {
                        return Err(Error::campaign("A truncation fault is invalid."));
                    }
                    target
                }
                FaultPolicy::HttpPartial {
                    maximum_bytes,
                    target,
                } => {
                    if *maximum_bytes == 0 || *maximum_bytes > self.limits.max_payload_bytes {
                        return Err(Error::campaign("A partial I/O limit is invalid."));
                    }
                    target
                }
                FaultPolicy::HttpDuplicate {
                    maximum_count,
                    target,
                } => {
                    if !(2..=16).contains(maximum_count) {
                        return Err(Error::campaign("A duplicate count is invalid."));
                    }
                    target
                }
                FaultPolicy::QueueDuplicate {
                    maximum_count,
                    queue,
                    target,
                } => {
                    if !(2..=16).contains(maximum_count)
                        || !valid_component(queue)
                        || !self.workload.iter().any(|workload| {
                            matches!(
                                workload,
                                Workload::Queue {
                                    queue: allowed_queue,
                                    target: allowed_target,
                                    ..
                                } if allowed_queue == queue && allowed_target == target
                            )
                        })
                    {
                        return Err(Error::campaign("A queue duplicate fault is invalid."));
                    }
                    target
                }
                FaultPolicy::QueueReorder { queue, target } => {
                    if !valid_component(queue)
                        || !self.workload.iter().any(|workload| {
                            matches!(
                                workload,
                                Workload::Queue {
                                    queue: allowed_queue,
                                    target: allowed_target,
                                    ..
                                } if allowed_queue == queue && allowed_target == target
                            )
                        })
                    {
                        return Err(Error::campaign("A queue reorder fault is invalid."));
                    }
                    target
                }
                FaultPolicy::HttpError { status, target } => {
                    if !(400..=599).contains(status) {
                        return Err(Error::campaign("An HTTP error status is invalid."));
                    }
                    target
                }
                FaultPolicy::HttpDrop { target }
                | FaultPolicy::HttpReset { target }
                | FaultPolicy::QueueDrop { target, .. }
                | FaultPolicy::ProcessRestart { target }
                | FaultPolicy::ProcessTerminate { target } => target,
            };
            if !services.contains(target.as_str()) {
                return Err(Error::campaign("A fault target is not allowlisted."));
            }
            if let FaultPolicy::QueueDrop { queue, target } = fault
                && (!valid_component(queue)
                    || !self.workload.iter().any(|workload| {
                        matches!(
                            workload,
                            Workload::Queue {
                                queue: allowed_queue,
                                target: allowed_target,
                                ..
                            } if allowed_queue == queue && allowed_target == target
                        )
                    }))
            {
                return Err(Error::campaign("A queue drop fault is invalid."));
            }
        }
        Ok(())
    }

    fn validate_oracles(&self) -> Result<(), Error> {
        for oracle in &self.oracle {
            match oracle {
                OraclePolicy::HttpStatus { status } if !(100..=599).contains(status) => {
                    return Err(Error::campaign("An oracle status is invalid."));
                }
                OraclePolicy::DuplicateSideEffect { signal }
                | OraclePolicy::Invariant { signal }
                    if !valid_component(signal) =>
                {
                    return Err(Error::campaign("An oracle signal is invalid."));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn validate_relative_path(path: &Path) -> Result<(), Error> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(Error::campaign(
            "The campaign path must stay in its workspace.",
        ));
    }
    Ok(())
}

fn portable_relative_path(root: &Path, path: &Path) -> Result<String, Error> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| Error::campaign("The seed World path is invalid."))?;
    let mut parts = Vec::new();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(Error::campaign("The seed World path is invalid."));
        };
        let part = part
            .to_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::campaign("The seed World path is not portable UTF-8."))?;
        parts.push(part);
    }
    if parts.is_empty() {
        return Err(Error::campaign("The seed World path is invalid."));
    }
    Ok(parts.join("/"))
}

fn digest_file(path: &Path) -> Result<Digest, Error> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 8_192];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(Digest::from_bytes(hasher.finalize().into()))
}

fn valid_image(value: Option<&str>) -> bool {
    value.is_some_and(|image| {
        if let Some(digest) = image.strip_prefix("sha256:") {
            return valid_sha256_hex(digest);
        }
        let Some((name, digest)) = image.split_once("@sha256:") else {
            return false;
        };
        !name.is_empty()
            && !name.starts_with('-')
            && !name.contains('@')
            && image.len() <= 512
            && name.bytes().all(|byte| byte.is_ascii_graphic())
            && valid_sha256_hex(digest)
    })
}

fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_kubernetes_service(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.as_bytes()[0].is_ascii_lowercase()
        && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn valid_kubernetes_prefix(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 40
        && value.as_bytes()[0].is_ascii_lowercase()
        && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn is_shell_program(path: &Path) -> bool {
    path.file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "bash"
                    | "cmd"
                    | "cmd.exe"
                    | "dash"
                    | "fish"
                    | "powershell"
                    | "powershell.exe"
                    | "pwsh"
                    | "sh"
                    | "zsh"
            )
        })
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_lowercase()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn valid_http_method(value: &str) -> bool {
    matches!(value, "DELETE" | "GET" | "HEAD" | "PATCH" | "POST" | "PUT")
}

fn valid_http_path(value: &str) -> bool {
    value.starts_with('/')
        && value.len() <= 2_048
        && !value.contains("//")
        && !value.split('/').any(|part| part == "..")
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

const fn default_max_processes() -> u16 {
    MAX_PROCESSES
}

const fn default_max_output_bytes() -> u64 {
    MAX_OUTPUT_BYTES
}

const fn default_max_fault_duration_ms() -> u64 {
    MAX_FAULT_DURATION_MS
}

const fn default_max_restarts() -> u16 {
    MAX_RESTARTS
}

pub fn loopback_address(address: SocketAddr) -> Result<SocketAddr, Error> {
    match address.ip() {
        IpAddr::V4(_) | IpAddr::V6(_) if address.ip().is_loopback() => Ok(address),
        _ => Err(Error::campaign("The target address must be loopback-only.")),
    }
}
