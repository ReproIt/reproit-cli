use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::{Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use reproit_core::{
    identity::FuzzCampaignId,
    model::{FuzzAction, FuzzCampaign, FuzzSignal},
};

use crate::{
    Error, ErrorCode,
    adapter::{IsolationScope, OperationDeadline, TargetAdapter},
    adapters::{
        campaign_resource_suffix, command,
        http::{HttpRequest, is_ready, send},
        process::copy_seed,
        queue::QueueAdapter,
    },
    campaign::{CampaignFile, OciRuntime, ServiceTarget, Workload},
    case_plan::CaseStore,
    limits::ExecutionLimits,
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const START_WAIT: Duration = Duration::from_secs(10);

impl OciRuntime {
    const fn program(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }
}

pub struct OciAdapter {
    campaign: CampaignFile,
    case_counter: u64,
    context: Option<String>,
    corpus: CaseStore,
    limits: ExecutionLimits,
    operation_timeout: Duration,
    resource_suffix: String,
    runtime: OciRuntime,
    workspace: PathBuf,
}

pub struct OciCase {
    active: BTreeMap<String, String>,
    case_directory: PathBuf,
    cleaned: bool,
    faults: BTreeMap<String, HttpFault>,
    network: String,
    network_created: bool,
    queue_faults: BTreeMap<(String, String), QueueFault>,
    queues: BTreeMap<(String, String), QueueAdapter>,
    signals: Vec<FuzzSignal>,
    started: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct HttpFault {
    delay: Duration,
    drop: bool,
    partial_bytes: Option<usize>,
    duplicate: u16,
    reset: bool,
    status: Option<u16>,
    timeout: Option<Duration>,
    truncate_bytes: Option<usize>,
}

#[derive(Debug, Default)]
struct QueueFault {
    drop: bool,
    duplicate: u16,
    reorder: bool,
}

impl OciAdapter {
    pub fn new(
        workspace: &Path,
        campaign: CampaignFile,
        corpus: CaseStore,
        context: Option<String>,
        campaign_id: FuzzCampaignId,
    ) -> Result<Self, Error> {
        campaign.validate()?;
        if campaign.adapter != "oci" {
            return Err(Error::adapter("The campaign does not use OCI workloads."));
        }
        let runtime = campaign
            .target
            .oci_runtime
            .ok_or_else(|| Error::adapter("The OCI runtime is missing."))?;
        let limits = campaign.execution_limits();
        let operation_timeout = limits.case_duration();
        let workspace = workspace.canonicalize()?;
        Ok(Self {
            campaign,
            case_counter: 0,
            context,
            corpus,
            limits,
            operation_timeout,
            resource_suffix: campaign_resource_suffix(&campaign_id),
            runtime,
            workspace,
        })
    }

    pub fn set_context(&mut self, context: Option<String>) {
        self.context = context;
    }

    pub fn set_corpus(&mut self, corpus: CaseStore) {
        self.corpus = corpus;
    }

    fn command(&self, arguments: &[String]) -> Result<(), Error> {
        command::run(
            self.runtime.program(),
            arguments,
            CONTROL_TIMEOUT.min(self.operation_timeout),
        )
    }

    fn cleanup_command(&self, arguments: &[String]) -> Result<(), Error> {
        command::run(
            self.runtime.program(),
            arguments,
            CONTROL_TIMEOUT.min(self.limits.case_duration()),
        )
    }

    fn container_name(&self, service: &str, counter: u64) -> String {
        format!("rf-{}-{counter:016x}-{service}", self.resource_suffix)
    }

    fn control_address(&self, service: &ServiceTarget) -> SocketAddr {
        if cfg!(target_os = "macos")
            && self.runtime == OciRuntime::Docker
            && service.listen.is_ipv4()
        {
            SocketAddr::new(Ipv6Addr::LOCALHOST.into(), service.listen.port())
        } else {
            service.listen
        }
    }

    fn start_container(
        &self,
        case: &mut OciCase,
        service: &ServiceTarget,
        deadline: OperationDeadline,
    ) -> Result<(), Error> {
        let container = case
            .active
            .get(&service.name)
            .ok_or_else(|| Error::adapter("The OCI container name is missing."))?;
        let image = service
            .image
            .as_deref()
            .ok_or_else(|| Error::adapter("The OCI image is missing."))?;
        let container_port = service
            .container_port
            .ok_or_else(|| Error::adapter("The OCI container port is missing."))?;
        let published = format!("{}:{container_port}", self.control_address(service));
        let mut arguments = vec![
            "run".to_owned(),
            "--detach".to_owned(),
            "--log-driver=none".to_owned(),
            "--name".to_owned(),
            container.clone(),
            "--network".to_owned(),
            case.network.clone(),
            "--publish".to_owned(),
            published,
            "--volume".to_owned(),
            format!("{}:/reproit/world:rw", case.case_directory.display()),
            "--env".to_owned(),
            "REPROIT_FUZZ_WORLD=/reproit/world".to_owned(),
            image.to_owned(),
        ];
        arguments.extend(service.arguments.iter().cloned());
        command::run(
            self.runtime.program(),
            &arguments,
            CONTROL_TIMEOUT.min(deadline.remaining()?),
        )?;
        case.started.insert(service.name.clone());
        Ok(())
    }

    fn apply_http(
        &self,
        case: &mut OciCase,
        target: &str,
        method: &str,
        path: &str,
        body_digest: reproit_core::identity::Digest,
    ) -> Result<(), Error> {
        let deadline = OperationDeadline::new(self.operation_timeout)?;
        let service = self.service(target)?;
        let fault = case.faults.remove(target).unwrap_or_default();
        deadline.wait(fault.delay)?;
        if fault.drop {
            case.signals.push(FuzzSignal::RequestTimeout {
                service: target.to_owned(),
            });
            return Ok(());
        }
        if fault.reset {
            case.signals.push(FuzzSignal::InvalidHttpResponse {
                service: target.to_owned(),
            });
            return Ok(());
        }
        if let Some(status) = fault.status {
            case.signals.push(FuzzSignal::HttpStatus {
                service: target.to_owned(),
                status,
            });
            return Ok(());
        }
        let body = self
            .corpus
            .get(body_digest)
            .ok_or_else(|| Error::adapter("The case payload is missing."))?;
        for _ in 0..usize::from(fault.duplicate.max(1)) {
            let response = send(
                &HttpRequest {
                    address: self.control_address(service),
                    body,
                    context: self.context.as_deref(),
                    host: &service.name,
                    method,
                    parent_operation: None,
                    path,
                    partial_bytes: fault.partial_bytes,
                    timeout: fault.timeout.map_or_else(
                        || deadline.remaining(),
                        |timeout| deadline.remaining().map(|remaining| remaining.min(timeout)),
                    )?,
                },
                usize::try_from(self.limits.max_output_bytes).unwrap_or(usize::MAX),
            );
            let response = match response {
                Ok(response) => response,
                Err(_) if fault.timeout.is_some() => {
                    case.signals.push(FuzzSignal::RequestTimeout {
                        service: target.to_owned(),
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            if fault
                .truncate_bytes
                .is_some_and(|maximum| response.body.len() > maximum)
            {
                case.signals.push(FuzzSignal::InvalidHttpResponse {
                    service: target.to_owned(),
                });
                continue;
            }
            case.signals.push(FuzzSignal::HttpStatus {
                service: target.to_owned(),
                status: response.status,
            });
        }
        Ok(())
    }

    fn apply_queue(
        &self,
        case: &mut OciCase,
        target: &str,
        queue: &str,
        payload_digest: reproit_core::identity::Digest,
    ) -> Result<(), Error> {
        let key = (target.to_owned(), queue.to_owned());
        let fault = case.queue_faults.remove(&key).unwrap_or_default();
        let adapter = case
            .queues
            .get_mut(&key)
            .ok_or_else(|| Error::adapter("The queue target is not allowlisted."))?;
        if fault.drop {
            case.signals.push(FuzzSignal::RequestTimeout {
                service: target.to_owned(),
            });
            return Ok(());
        }
        let payload = self
            .corpus
            .get(payload_digest)
            .ok_or_else(|| Error::adapter("The queue payload is missing."))?;
        adapter.deliver(payload.to_vec(), self.context.as_deref(), None)?;
        if fault.reorder {
            adapter.reorder();
        }
        for _ in 1..fault.duplicate.max(1) {
            adapter.duplicate_front()?;
        }
        Ok(())
    }

    fn service(&self, target: &str) -> Result<&ServiceTarget, Error> {
        self.campaign
            .target
            .services
            .iter()
            .find(|service| service.name == target)
            .ok_or_else(|| Error::adapter("The OCI target is not allowlisted."))
    }
}

impl TargetAdapter for OciAdapter {
    type Case = OciCase;

    fn isolation_scope(&self) -> IsolationScope {
        IsolationScope::ProcessNetworkAndWorld
    }

    fn validate(&self, campaign: &FuzzCampaign) -> Result<(), Error> {
        use reproit_core::model::Validate as _;

        campaign.validate()?;
        if campaign.adapter != "oci" || campaign.limits != self.limits.campaign {
            return Err(Error::adapter(
                "The OCI campaign does not match this adapter.",
            ));
        }
        Ok(())
    }

    fn payload_bytes(&self, action: &FuzzAction) -> Result<u64, Error> {
        let digest = match action {
            FuzzAction::SendHttp { body_digest, .. } => Some(*body_digest),
            FuzzAction::SendQueue { payload_digest, .. } => Some(*payload_digest),
            _ => None,
        };
        let Some(digest) = digest else {
            return Ok(0);
        };
        let bytes = self
            .corpus
            .get(digest)
            .ok_or_else(|| Error::adapter("The case payload is missing."))?;
        u64::try_from(bytes.len())
            .map_err(|_| Error::new(ErrorCode::Bounds, "The payload size is invalid."))
    }

    fn sync_corpus(&mut self, corpus: &CaseStore) -> Result<(), Error> {
        self.corpus.replace_from(corpus);
        Ok(())
    }

    fn set_operation_timeout(&mut self, timeout: Duration) -> Result<(), Error> {
        if timeout.is_zero() {
            return Err(Error::new(
                ErrorCode::Timeout,
                "The case reached its time limit.",
            ));
        }
        self.operation_timeout = timeout;
        Ok(())
    }

    fn restore_seed(&mut self, _campaign: &FuzzCampaign) -> Result<Self::Case, Error> {
        let counter = self.case_counter;
        self.case_counter = self
            .case_counter
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorCode::Bounds, "The case counter overflowed."))?;
        let active = self
            .campaign
            .target
            .services
            .iter()
            .map(|service| {
                (
                    service.name.clone(),
                    self.container_name(&service.name, counter),
                )
            })
            .collect();
        let network = format!("rf-{}-{counter:016x}", self.resource_suffix);
        let case_root = self.workspace.join(".reproit").join("fuzz-cases");
        fs::create_dir_all(&case_root)?;
        let case_directory = case_root.join(format!("oci-{}-{counter:016x}", self.resource_suffix));
        fs::create_dir(&case_directory)?;
        let seed = self.workspace.join(&self.campaign.target.seed_world);
        if let Err(error) = copy_seed(&seed, &case_directory, self.limits.campaign.max_total_bytes)
        {
            let _ = fs::remove_dir_all(&case_directory);
            return Err(error);
        }
        let max_messages = usize::from(self.limits.campaign.max_actions_per_case)
            .saturating_mul(16)
            .min(65_536);
        let max_message_bytes = usize::try_from(self.limits.campaign.max_payload_bytes)
            .map_err(|_| Error::new(ErrorCode::Bounds, "The queue payload limit is invalid."))?;
        let mut queues = BTreeMap::new();
        for workload in &self.campaign.workload {
            if let Workload::Queue { queue, target, .. } = workload {
                queues
                    .entry((target.clone(), queue.clone()))
                    .or_insert(QueueAdapter::new(max_messages, max_message_bytes)?);
            }
        }
        Ok(OciCase {
            active,
            case_directory,
            cleaned: false,
            faults: BTreeMap::new(),
            network,
            network_created: false,
            queue_faults: BTreeMap::new(),
            queues,
            signals: Vec::new(),
            started: BTreeSet::new(),
        })
    }

    fn start(&mut self, case: &mut Self::Case) -> Result<(), Error> {
        let deadline = OperationDeadline::new(self.operation_timeout)?;
        command::run(
            self.runtime.program(),
            &[
                "network".to_owned(),
                "create".to_owned(),
                case.network.clone(),
            ],
            CONTROL_TIMEOUT.min(deadline.remaining()?),
        )?;
        case.network_created = true;
        for service in &self.campaign.target.services {
            self.start_container(case, service, deadline)?;
        }
        let startup_limit = OperationDeadline::new(START_WAIT.min(deadline.remaining()?))?;
        for service in &self.campaign.target.services {
            while !is_ready(
                self.control_address(service),
                &service.name,
                Duration::from_millis(250).min(startup_limit.remaining()?),
                usize::try_from(self.limits.max_output_bytes).unwrap_or(usize::MAX),
            ) {
                startup_limit.wait(Duration::from_millis(10))?;
            }
        }
        Ok(())
    }

    // Keep the exhaustive action dispatch at the adapter boundary.
    #[allow(clippy::too_many_lines)]
    fn apply(&mut self, case: &mut Self::Case, action: &FuzzAction) -> Result<(), Error> {
        let target = action.target();
        let container = case
            .active
            .get(target)
            .ok_or_else(|| Error::adapter("The OCI target is not allowlisted."))?
            .clone();
        match action {
            FuzzAction::SendHttp {
                body_digest,
                method,
                path,
                ..
            } => self.apply_http(case, target, method, path, *body_digest),
            FuzzAction::SendQueue {
                payload_digest,
                queue,
                ..
            } => self.apply_queue(case, target, queue, *payload_digest),
            FuzzAction::HttpDelay { delay_ms, .. } => {
                case.faults.entry(target.to_owned()).or_default().delay =
                    Duration::from_millis(*delay_ms);
                Ok(())
            }
            FuzzAction::HttpDrop { .. } => {
                case.faults.entry(target.to_owned()).or_default().drop = true;
                Ok(())
            }
            FuzzAction::HttpReset { .. } => {
                case.faults.entry(target.to_owned()).or_default().reset = true;
                Ok(())
            }
            FuzzAction::HttpPartial { maximum_bytes, .. } => {
                case.faults
                    .entry(target.to_owned())
                    .or_default()
                    .partial_bytes = Some(usize::try_from(*maximum_bytes).map_err(|_| {
                    Error::new(ErrorCode::Bounds, "The partial I/O limit is invalid.")
                })?);
                Ok(())
            }
            FuzzAction::HttpTruncate { maximum_bytes, .. } => {
                case.faults
                    .entry(target.to_owned())
                    .or_default()
                    .truncate_bytes = Some(usize::try_from(*maximum_bytes).map_err(|_| {
                    Error::new(ErrorCode::Bounds, "The truncation limit is invalid.")
                })?);
                Ok(())
            }
            FuzzAction::HttpTimeout { maximum_ms, .. } => {
                case.faults.entry(target.to_owned()).or_default().timeout =
                    Some(Duration::from_millis(*maximum_ms));
                Ok(())
            }
            FuzzAction::HttpDuplicate { count, .. } => {
                case.faults.entry(target.to_owned()).or_default().duplicate = *count;
                Ok(())
            }
            FuzzAction::HttpError { status, .. } => {
                case.faults.entry(target.to_owned()).or_default().status = Some(*status);
                Ok(())
            }
            FuzzAction::QueueDrop { queue, .. } => {
                let key = (target.to_owned(), queue.clone());
                if !case.queues.contains_key(&key) {
                    return Err(Error::adapter("The queue target is not allowlisted."));
                }
                case.queue_faults.entry(key).or_default().drop = true;
                Ok(())
            }
            FuzzAction::QueueDuplicate { count, queue, .. } => {
                let key = (target.to_owned(), queue.clone());
                if !case.queues.contains_key(&key) {
                    return Err(Error::adapter("The queue target is not allowlisted."));
                }
                case.queue_faults.entry(key).or_default().duplicate = *count;
                Ok(())
            }
            FuzzAction::QueueReorder { queue, .. } => {
                let key = (target.to_owned(), queue.clone());
                if !case.queues.contains_key(&key) {
                    return Err(Error::adapter("The queue target is not allowlisted."));
                }
                case.queue_faults.entry(key).or_default().reorder = true;
                Ok(())
            }
            FuzzAction::ProcessPause { duration_ms, .. } => {
                let deadline = OperationDeadline::new(self.operation_timeout)?;
                command::run(
                    self.runtime.program(),
                    &["pause".to_owned(), container.clone()],
                    CONTROL_TIMEOUT.min(deadline.remaining()?),
                )?;
                if let Err(error) = deadline.wait(Duration::from_millis(*duration_ms)) {
                    let _ = self.cleanup_command(&["unpause".to_owned(), container]);
                    return Err(error);
                }
                command::run(
                    self.runtime.program(),
                    &["unpause".to_owned(), container],
                    CONTROL_TIMEOUT.min(deadline.remaining()?),
                )
            }
            FuzzAction::ProcessResume { .. } => self.command(&["unpause".to_owned(), container]),
            FuzzAction::ProcessRestart { .. } => self.command(&["restart".to_owned(), container]),
            FuzzAction::ProcessTerminate { .. } => self.command(&["stop".to_owned(), container]),
        }
    }

    fn observe(&mut self, case: &mut Self::Case) -> Result<Vec<FuzzSignal>, Error> {
        let deadline = OperationDeadline::new(self.operation_timeout)?;
        for (service, container) in &case.active {
            let output = command::output(
                self.runtime.program(),
                &[
                    "inspect".to_owned(),
                    "--format={{.State.Running}}".to_owned(),
                    container.clone(),
                ],
                CONTROL_TIMEOUT.min(deadline.remaining()?),
                16,
            )?;
            if output.as_deref() != Some(b"true\n") {
                case.signals.push(FuzzSignal::ProcessFailure {
                    service: service.clone(),
                });
            }
        }
        Ok(case.signals.clone())
    }

    fn cleanup(&mut self, mut case: Self::Case) -> Result<(), Error> {
        if case.cleaned {
            return Ok(());
        }
        let mut first_error = None;
        for service in &case.started {
            if let Some(container) = case.active.get(service)
                && let Err(error) = self.cleanup_command(&[
                    "rm".to_owned(),
                    "--force".to_owned(),
                    container.clone(),
                ])
            {
                first_error.get_or_insert(error);
            }
        }
        if case.network_created
            && let Err(error) =
                self.cleanup_command(&["network".to_owned(), "rm".to_owned(), case.network.clone()])
        {
            first_error.get_or_insert(error);
        }
        for queue in case.queues.values_mut() {
            queue.clear();
        }
        if let Err(error) = fs::remove_dir_all(&case.case_directory) {
            first_error.get_or_insert(error.into());
        }
        case.cleaned = true;
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
