use std::{
    collections::BTreeMap,
    path::Path,
    process::{Child, Command, Stdio},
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
        queue::QueueAdapter,
    },
    campaign::{CampaignFile, ServiceTarget, Workload},
    case_plan::CaseStore,
    limits::ExecutionLimits,
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const START_WAIT: Duration = Duration::from_secs(15);

pub struct KubernetesAdapter {
    campaign: CampaignFile,
    case_counter: u64,
    context: Option<String>,
    corpus: CaseStore,
    limits: ExecutionLimits,
    namespace_prefix: String,
    operation_timeout: Duration,
    resource_suffix: String,
}

pub struct KubernetesCase {
    cleaned: bool,
    faults: BTreeMap<String, HttpFault>,
    namespace: String,
    namespace_created: bool,
    port_forwards: BTreeMap<String, Child>,
    queue_faults: BTreeMap<(String, String), QueueFault>,
    queues: BTreeMap<(String, String), QueueAdapter>,
    signals: Vec<FuzzSignal>,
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

impl KubernetesAdapter {
    pub fn new(
        workspace: &Path,
        campaign: CampaignFile,
        corpus: CaseStore,
        context: Option<String>,
        campaign_id: FuzzCampaignId,
    ) -> Result<Self, Error> {
        campaign.validate()?;
        if campaign.adapter != "kubernetes" {
            return Err(Error::adapter("The campaign does not use Kubernetes."));
        }
        campaign.require_empty_seed_world(workspace)?;
        let namespace_prefix = campaign
            .target
            .kubernetes_namespace
            .clone()
            .ok_or_else(|| Error::adapter("The Kubernetes namespace prefix is missing."))?;
        let limits = campaign.execution_limits();
        let operation_timeout = limits.case_duration();
        Ok(Self {
            campaign,
            case_counter: 0,
            context,
            corpus,
            limits,
            namespace_prefix,
            operation_timeout,
            resource_suffix: campaign_resource_suffix(&campaign_id),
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
            "kubectl",
            arguments,
            CONTROL_TIMEOUT.min(self.operation_timeout),
        )
    }

    fn command_until(arguments: &[String], deadline: OperationDeadline) -> Result<(), Error> {
        command::run(
            "kubectl",
            arguments,
            CONTROL_TIMEOUT.min(deadline.remaining()?),
        )
    }

    fn cleanup_command(&self, arguments: &[String]) -> Result<(), Error> {
        command::run("kubectl", arguments, self.limits.case_duration())
    }

    fn namespaced_command(&self, namespace: &str, arguments: Vec<String>) -> Result<(), Error> {
        let mut scoped = vec!["--namespace".to_owned(), namespace.to_owned()];
        scoped.extend(arguments);
        self.command(&scoped)
    }

    fn namespaced_command_until(
        namespace: &str,
        arguments: Vec<String>,
        deadline: OperationDeadline,
    ) -> Result<(), Error> {
        let mut scoped = vec!["--namespace".to_owned(), namespace.to_owned()];
        scoped.extend(arguments);
        Self::command_until(&scoped, deadline)
    }

    fn apply_network_policy(namespace: &str, deadline: OperationDeadline) -> Result<(), Error> {
        let policy = serde_json::json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": { "name": "reproit-case-isolation", "namespace": namespace },
            "spec": {
                "egress": [
                    {
                        "to": [{
                            "namespaceSelector": {
                                "matchLabels": { "kubernetes.io/metadata.name": namespace }
                            }
                        }]
                    },
                    {
                        "ports": [
                            { "port": 53, "protocol": "TCP" },
                            { "port": 53, "protocol": "UDP" }
                        ],
                        "to": [{
                            "namespaceSelector": {
                                "matchLabels": { "kubernetes.io/metadata.name": "kube-system" }
                            }
                        }]
                    }
                ],
                "ingress": [{
                    "from": [{
                        "namespaceSelector": {
                            "matchLabels": { "kubernetes.io/metadata.name": namespace }
                        }
                    }]
                }],
                "podSelector": {},
                "policyTypes": ["Ingress", "Egress"]
            }
        });
        let input = serde_json::to_vec(&policy)
            .map_err(|_| Error::adapter("The Kubernetes network policy is invalid."))?;
        command::run_with_input(
            "kubectl",
            &["apply".to_owned(), "--filename=-".to_owned()],
            &input,
            CONTROL_TIMEOUT.min(deadline.remaining()?),
        )
    }

    fn create_service(
        &self,
        namespace: &str,
        service: &ServiceTarget,
        deadline: OperationDeadline,
    ) -> Result<(), Error> {
        let image = service
            .image
            .as_deref()
            .ok_or_else(|| Error::adapter("The Kubernetes image is missing."))?;
        let port = service
            .container_port
            .ok_or_else(|| Error::adapter("The Kubernetes container port is missing."))?;
        let resources = serde_json::json!({
            "apiVersion": "v1",
            "items": [
                {
                    "apiVersion": "apps/v1",
                    "kind": "Deployment",
                    "metadata": { "name": service.name, "namespace": namespace },
                    "spec": {
                        "replicas": 1,
                        "selector": { "matchLabels": { "app": service.name } },
                        "template": {
                            "metadata": { "labels": { "app": service.name } },
                            "spec": {
                                "containers": [{
                                    "args": service.arguments,
                                    "env": [{
                                        "name": "REPROIT_FUZZ_WORLD",
                                        "value": "/reproit/world"
                                    }],
                                    "image": image,
                                    "imagePullPolicy": "IfNotPresent",
                                    "name": service.name,
                                    "ports": [{ "containerPort": port }],
                                    "readinessProbe": {
                                        "failureThreshold": 30,
                                        "periodSeconds": 1,
                                        "tcpSocket": { "port": port },
                                        "timeoutSeconds": 1
                                    },
                                    "volumeMounts": [{
                                        "mountPath": "/reproit/world",
                                        "name": "reproit-world"
                                    }]
                                }],
                                "volumes": [{
                                    "emptyDir": {},
                                    "name": "reproit-world"
                                }]
                            }
                        }
                    }
                },
                {
                    "apiVersion": "v1",
                    "kind": "Service",
                    "metadata": { "name": service.name, "namespace": namespace },
                    "spec": {
                        "ports": [{ "port": port, "targetPort": port }],
                        "selector": { "app": service.name }
                    }
                }
            ],
            "kind": "List"
        });
        let input = serde_json::to_vec(&resources)
            .map_err(|_| Error::adapter("The Kubernetes workload resources are invalid."))?;
        command::run_with_input(
            "kubectl",
            &["apply".to_owned(), "--filename=-".to_owned()],
            &input,
            CONTROL_TIMEOUT.min(deadline.remaining()?),
        )?;
        Self::namespaced_command_until(
            namespace,
            vec![
                "rollout".to_owned(),
                "status".to_owned(),
                format!("deployment/{}", service.name),
                format!(
                    "--timeout={}s",
                    self.limits.case_duration().as_secs().max(1)
                ),
            ],
            deadline,
        )
    }

    fn start_port_forward(namespace: &str, service: &ServiceTarget) -> Result<Child, Error> {
        let host_port = service.listen.port();
        let container_port = service
            .container_port
            .ok_or_else(|| Error::adapter("The Kubernetes container port is missing."))?;
        Command::new("kubectl")
            .args([
                "--namespace",
                namespace,
                "port-forward",
                &format!("service/{}", service.name),
                &format!("{host_port}:{container_port}"),
                "--address=127.0.0.1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(Into::into)
    }

    fn apply_http(
        &self,
        case: &mut KubernetesCase,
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
                    address: service.listen,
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
        case: &mut KubernetesCase,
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
            .ok_or_else(|| Error::adapter("The Kubernetes target is not allowlisted."))
    }
}

impl TargetAdapter for KubernetesAdapter {
    type Case = KubernetesCase;

    fn isolation_scope(&self) -> IsolationScope {
        IsolationScope::ProcessNetworkAndWorld
    }

    fn validate(&self, campaign: &FuzzCampaign) -> Result<(), Error> {
        use reproit_core::model::Validate as _;

        campaign.validate()?;
        if campaign.adapter != "kubernetes" || campaign.limits != self.limits.campaign {
            return Err(Error::adapter(
                "The Kubernetes campaign does not match this adapter.",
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
        let prefix = &self.namespace_prefix[..self.namespace_prefix.len().min(33)];
        let namespace = format!("{prefix}-{}-{counter:016x}", self.resource_suffix);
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
        Ok(KubernetesCase {
            cleaned: false,
            faults: BTreeMap::new(),
            namespace,
            namespace_created: false,
            port_forwards: BTreeMap::new(),
            queue_faults: BTreeMap::new(),
            queues,
            signals: Vec::new(),
        })
    }

    fn start(&mut self, case: &mut Self::Case) -> Result<(), Error> {
        let deadline = OperationDeadline::new(self.operation_timeout)?;
        Self::command_until(
            &[
                "create".to_owned(),
                "namespace".to_owned(),
                case.namespace.clone(),
            ],
            deadline,
        )?;
        case.namespace_created = true;
        Self::apply_network_policy(&case.namespace, deadline)?;
        for service in &self.campaign.target.services {
            self.create_service(&case.namespace, service, deadline)?;
            let child = Self::start_port_forward(&case.namespace, service)?;
            case.port_forwards.insert(service.name.clone(), child);
        }
        let startup_limit = OperationDeadline::new(START_WAIT.min(deadline.remaining()?))?;
        for service in &self.campaign.target.services {
            loop {
                if is_ready(
                    service.listen,
                    &service.name,
                    Duration::from_secs(2).min(startup_limit.remaining()?),
                    usize::try_from(self.limits.max_output_bytes).unwrap_or(usize::MAX),
                ) {
                    break;
                }
                if case
                    .port_forwards
                    .get_mut(&service.name)
                    .is_some_and(|child| child.try_wait().ok().flatten().is_some())
                {
                    return Err(Error::adapter("A Kubernetes port forward stopped."));
                }
                startup_limit.wait(Duration::from_millis(100))?;
            }
        }
        Ok(())
    }

    // Keep the exhaustive action dispatch at the adapter boundary.
    #[allow(clippy::too_many_lines)]
    fn apply(&mut self, case: &mut Self::Case, action: &FuzzAction) -> Result<(), Error> {
        let target = action.target();
        self.service(target)?;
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
            FuzzAction::ProcessRestart { .. } => self.namespaced_command(
                &case.namespace,
                vec![
                    "rollout".to_owned(),
                    "restart".to_owned(),
                    format!("deployment/{target}"),
                ],
            ),
            FuzzAction::ProcessTerminate { .. } => self.namespaced_command(
                &case.namespace,
                vec![
                    "scale".to_owned(),
                    "deployment".to_owned(),
                    target.to_owned(),
                    "--replicas=0".to_owned(),
                ],
            ),
            FuzzAction::ProcessResume { .. } => self.namespaced_command(
                &case.namespace,
                vec![
                    "scale".to_owned(),
                    "deployment".to_owned(),
                    target.to_owned(),
                    "--replicas=1".to_owned(),
                ],
            ),
            FuzzAction::ProcessPause { .. } => Err(Error::adapter(
                "The Kubernetes adapter does not support process pause.",
            )),
        }
    }

    fn observe(&mut self, case: &mut Self::Case) -> Result<Vec<FuzzSignal>, Error> {
        let deadline = OperationDeadline::new(self.operation_timeout)?;
        for service in &self.campaign.target.services {
            let output = command::output(
                "kubectl",
                &[
                    "--namespace".to_owned(),
                    case.namespace.clone(),
                    "get".to_owned(),
                    "deployment".to_owned(),
                    service.name.clone(),
                    "--output=jsonpath={.status.availableReplicas}".to_owned(),
                ],
                CONTROL_TIMEOUT.min(deadline.remaining()?),
                16,
            )?;
            if output.as_deref() != Some(b"1") {
                case.signals.push(FuzzSignal::ProcessFailure {
                    service: service.name.clone(),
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
        for child in case.port_forwards.values_mut() {
            if child.try_wait()?.is_none()
                && let Err(error) = child.kill().and_then(|()| child.wait().map(|_| ()))
            {
                first_error.get_or_insert(error.into());
            }
        }
        if case.namespace_created
            && let Err(error) = self.cleanup_command(&[
                "delete".to_owned(),
                "namespace".to_owned(),
                case.namespace.clone(),
                "--ignore-not-found=true".to_owned(),
                "--wait=true".to_owned(),
                format!(
                    "--timeout={}s",
                    self.limits.case_duration().as_secs().max(1)
                ),
            ])
        {
            first_error.get_or_insert(error);
        }
        for queue in case.queues.values_mut() {
            queue.clear();
        }
        case.cleaned = true;
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
