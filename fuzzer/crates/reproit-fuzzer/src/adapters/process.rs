use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{ChildStderr, ChildStdout, Command, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use reproit_core::{
    identity::FuzzCampaignId,
    model::{FuzzAction, FuzzCampaign, FuzzSignal},
};

use crate::{
    Error, ErrorCode,
    adapter::{IsolationScope, OperationDeadline, TargetAdapter},
    adapters::{
        campaign_resource_suffix,
        http::{HttpRequest, is_ready, send},
        queue::QueueAdapter,
    },
    campaign::{CampaignFile, ServiceTarget, Workload},
    case_plan::CaseStore,
    limits::ExecutionLimits,
    platform,
};

use reproit_sdk_platform::process::{CLEANUP_TIMEOUT, ProcessTree, finish_reader};

const START_WAIT: Duration = Duration::from_secs(5);

pub struct NativeProcessAdapter {
    campaign: CampaignFile,
    case_counter: u64,
    context: Option<String>,
    corpus: CaseStore,
    limits: ExecutionLimits,
    operation_timeout: Duration,
    resource_suffix: String,
    workspace: PathBuf,
}

pub struct ProcessCase {
    case_directory: PathBuf,
    cleaned: bool,
    faults: BTreeMap<String, HttpFault>,
    processes: BTreeMap<String, ProcessSlot>,
    queue_faults: BTreeMap<(String, String), QueueFault>,
    queues: BTreeMap<(String, String), QueueAdapter>,
    signals: Vec<FuzzSignal>,
}

impl ProcessCase {
    pub fn take_delivered_work(
        &mut self,
        target: &str,
        queue: &str,
    ) -> Option<crate::adapters::queue::DeliveredWork> {
        self.queues
            .get_mut(&(target.to_owned(), queue.to_owned()))
            .and_then(QueueAdapter::receive)
    }
}

struct ProcessSlot {
    child: Option<ProcessTree>,
    config: ServiceTarget,
    output: Vec<JoinHandle<OutputCapture>>,
    program: PathBuf,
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

#[derive(Debug)]
struct OutputCapture {
    bytes: u64,
    overflow: bool,
}

impl NativeProcessAdapter {
    pub fn new(
        workspace: &Path,
        campaign: CampaignFile,
        corpus: CaseStore,
        context: Option<String>,
        campaign_id: FuzzCampaignId,
    ) -> Result<Self, Error> {
        campaign.validate()?;
        let workspace = workspace.canonicalize()?;
        let limits = campaign.execution_limits();
        let operation_timeout = limits.case_duration();
        Ok(Self {
            campaign,
            case_counter: 0,
            context,
            corpus,
            limits,
            operation_timeout,
            resource_suffix: campaign_resource_suffix(&campaign_id),
            workspace,
        })
    }

    pub fn set_context(&mut self, context: Option<String>) {
        self.context = context;
    }

    pub fn set_corpus(&mut self, corpus: CaseStore) {
        self.corpus = corpus;
    }

    fn spawn_process(
        case_directory: &Path,
        slot: &mut ProcessSlot,
        max_output_bytes: u64,
    ) -> Result<(), Error> {
        if slot.child.is_some() {
            return Err(Error::adapter("The service process already exists."));
        }
        let mut command = Command::new(&slot.program);
        command
            .args(&slot.config.arguments)
            .current_dir(case_directory)
            .env("REPROIT_FUZZ_TARGET", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = ProcessTree::spawn(command)?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| Error::adapter("The service output stream is unavailable."))?;
        let stderr = child
            .take_stderr()
            .ok_or_else(|| Error::adapter("The service error stream is unavailable."))?;
        slot.output.push(drain_output(stdout, max_output_bytes));
        slot.output.push(drain_error(stderr, max_output_bytes));
        slot.child = Some(child);
        Ok(())
    }

    fn stop_process(slot: &mut ProcessSlot) -> Result<(), Error> {
        if let Some(mut child) = slot.child.take() {
            child.terminate()?;
        }
        Ok(())
    }

    fn apply_http(
        &self,
        case: &mut ProcessCase,
        target: &str,
        method: &str,
        path: &str,
        body_digest: reproit_core::identity::Digest,
    ) -> Result<(), Error> {
        let deadline = OperationDeadline::new(self.operation_timeout)?;
        let slot = case
            .processes
            .get(target)
            .ok_or_else(|| Error::adapter("The HTTP target is not allowlisted."))?;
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
        let attempts = usize::from(fault.duplicate.max(1));
        for _ in 0..attempts {
            let response = send(
                &HttpRequest {
                    address: slot.config.listen,
                    body,
                    context: self.context.as_deref(),
                    host: &slot.config.name,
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

    fn process_mut<'a>(
        case: &'a mut ProcessCase,
        target: &str,
    ) -> Result<&'a mut ProcessSlot, Error> {
        case.processes
            .get_mut(target)
            .ok_or_else(|| Error::adapter("The process target is not allowlisted."))
    }

    fn apply_queue(
        &self,
        case: &mut ProcessCase,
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
}

impl TargetAdapter for NativeProcessAdapter {
    type Case = ProcessCase;

    fn isolation_scope(&self) -> IsolationScope {
        IsolationScope::Shared
    }

    fn validate(&self, campaign: &FuzzCampaign) -> Result<(), Error> {
        use reproit_core::model::Validate as _;

        campaign.validate()?;
        if campaign.adapter != "native-process"
            || campaign.limits != self.limits.campaign
            || self.campaign.target.services.len() > usize::from(self.limits.max_processes)
        {
            return Err(Error::adapter(
                "The native process campaign does not match this adapter.",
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
        let mut processes = BTreeMap::new();
        for service in &self.campaign.target.services {
            let program = self.workspace.join(&service.program).canonicalize()?;
            if !program.starts_with(&self.workspace) || !program.is_file() {
                return Err(Error::adapter(
                    "The service program is outside the campaign workspace.",
                ));
            }
            processes.insert(
                service.name.clone(),
                ProcessSlot {
                    child: None,
                    config: service.clone(),
                    output: Vec::new(),
                    program,
                },
            );
        }
        let case_root = self.workspace.join(".reproit").join("fuzz-cases");
        fs::create_dir_all(&case_root)?;
        let case_directory = case_root.join(format!(
            "native-{}-{:016x}",
            self.resource_suffix, self.case_counter
        ));
        self.case_counter = self
            .case_counter
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorCode::Bounds, "The case counter overflowed."))?;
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
        Ok(ProcessCase {
            case_directory,
            cleaned: false,
            faults: BTreeMap::new(),
            processes,
            queue_faults: BTreeMap::new(),
            queues,
            signals: Vec::new(),
        })
    }

    fn start(&mut self, case: &mut Self::Case) -> Result<(), Error> {
        let deadline = OperationDeadline::new(self.operation_timeout)?;
        for slot in case.processes.values_mut() {
            Self::spawn_process(&case.case_directory, slot, self.limits.max_output_bytes)?;
        }
        let startup_deadline = Instant::now() + START_WAIT.min(deadline.remaining()?);
        for slot in case.processes.values_mut() {
            loop {
                if is_ready(
                    slot.config.listen,
                    &slot.config.name,
                    Duration::from_millis(250).min(deadline.remaining()?),
                    usize::try_from(self.limits.max_output_bytes).unwrap_or(usize::MAX),
                ) {
                    break;
                }
                if slot
                    .child
                    .as_mut()
                    .is_some_and(|child| child.try_wait().ok().flatten().is_some())
                {
                    return Err(Error::adapter("A service exited during startup."));
                }
                if Instant::now() >= startup_deadline || deadline.remaining().is_err() {
                    return Err(Error::new(
                        ErrorCode::Timeout,
                        "A service did not start before the startup limit.",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }

    // Keep the exhaustive action dispatch at the adapter boundary.
    #[allow(clippy::too_many_lines)]
    fn apply(&mut self, case: &mut Self::Case, action: &FuzzAction) -> Result<(), Error> {
        match action {
            FuzzAction::SendHttp {
                body_digest,
                method,
                path,
                target,
                ..
            } => self.apply_http(case, target, method, path, *body_digest),
            FuzzAction::SendQueue {
                payload_digest,
                queue,
                target,
                ..
            } => self.apply_queue(case, target, queue, *payload_digest),
            FuzzAction::HttpDelay {
                delay_ms, target, ..
            } => {
                case.faults.entry(target.clone()).or_default().delay =
                    Duration::from_millis(*delay_ms);
                Ok(())
            }
            FuzzAction::HttpDrop { target, .. } => {
                case.faults.entry(target.clone()).or_default().drop = true;
                Ok(())
            }
            FuzzAction::HttpReset { target, .. } => {
                case.faults.entry(target.clone()).or_default().reset = true;
                Ok(())
            }
            FuzzAction::HttpPartial {
                maximum_bytes,
                target,
                ..
            } => {
                case.faults.entry(target.clone()).or_default().partial_bytes =
                    Some(usize::try_from(*maximum_bytes).map_err(|_| {
                        Error::new(ErrorCode::Bounds, "The partial I/O limit is invalid.")
                    })?);
                Ok(())
            }
            FuzzAction::HttpTruncate {
                maximum_bytes,
                target,
                ..
            } => {
                case.faults
                    .entry(target.clone())
                    .or_default()
                    .truncate_bytes = Some(usize::try_from(*maximum_bytes).map_err(|_| {
                    Error::new(ErrorCode::Bounds, "The truncation limit is invalid.")
                })?);
                Ok(())
            }
            FuzzAction::HttpTimeout {
                maximum_ms, target, ..
            } => {
                case.faults.entry(target.clone()).or_default().timeout =
                    Some(Duration::from_millis(*maximum_ms));
                Ok(())
            }
            FuzzAction::HttpDuplicate { count, target, .. } => {
                case.faults.entry(target.clone()).or_default().duplicate = *count;
                Ok(())
            }
            FuzzAction::HttpError { status, target, .. } => {
                case.faults.entry(target.clone()).or_default().status = Some(*status);
                Ok(())
            }
            FuzzAction::QueueDrop { queue, target, .. } => {
                let key = (target.clone(), queue.clone());
                if !case.queues.contains_key(&key) {
                    return Err(Error::adapter("The queue target is not allowlisted."));
                }
                case.queue_faults.entry(key).or_default().drop = true;
                Ok(())
            }
            FuzzAction::QueueDuplicate {
                count,
                queue,
                target,
                ..
            } => {
                let key = (target.clone(), queue.clone());
                if !case.queues.contains_key(&key) {
                    return Err(Error::adapter("The queue target is not allowlisted."));
                }
                case.queue_faults.entry(key).or_default().duplicate = *count;
                Ok(())
            }
            FuzzAction::QueueReorder { queue, target, .. } => {
                let key = (target.clone(), queue.clone());
                if !case.queues.contains_key(&key) {
                    return Err(Error::adapter("The queue target is not allowlisted."));
                }
                case.queue_faults.entry(key).or_default().reorder = true;
                Ok(())
            }
            FuzzAction::ProcessPause {
                duration_ms,
                target,
                ..
            } => {
                let deadline = OperationDeadline::new(self.operation_timeout)?;
                let slot = Self::process_mut(case, target)?;
                let child = slot
                    .child
                    .as_ref()
                    .ok_or_else(|| Error::adapter("The service process is not running."))?;
                platform::pause_process(child.id(), deadline.remaining()?)?;
                if let Err(error) = deadline.wait(Duration::from_millis(*duration_ms)) {
                    if let Ok(remaining) = deadline.remaining() {
                        let _ = platform::resume_process(child.id(), remaining);
                    }
                    return Err(error);
                }
                platform::resume_process(child.id(), deadline.remaining()?)?;
                Ok(())
            }
            FuzzAction::ProcessResume { target, .. } => {
                let deadline = OperationDeadline::new(self.operation_timeout)?;
                let slot = Self::process_mut(case, target)?;
                let child = slot
                    .child
                    .as_ref()
                    .ok_or_else(|| Error::adapter("The service process is not running."))?;
                platform::resume_process(child.id(), deadline.remaining()?)?;
                Ok(())
            }
            FuzzAction::ProcessRestart { target, .. } => {
                let case_directory = case.case_directory.clone();
                let slot = Self::process_mut(case, target)?;
                Self::stop_process(slot)?;
                join_output(slot)?;
                Self::spawn_process(&case_directory, slot, self.limits.max_output_bytes)
            }
            FuzzAction::ProcessTerminate { target, .. } => {
                let slot = Self::process_mut(case, target)?;
                Self::stop_process(slot)
            }
        }
    }

    fn observe(&mut self, case: &mut Self::Case) -> Result<Vec<FuzzSignal>, Error> {
        for (name, slot) in &mut case.processes {
            if slot
                .child
                .as_mut()
                .is_some_and(|child| child.try_wait().ok().flatten().is_some())
            {
                case.signals.push(FuzzSignal::ProcessFailure {
                    service: name.clone(),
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
        for slot in case.processes.values_mut() {
            if let Err(error) = Self::stop_process(slot) {
                first_error.get_or_insert(error);
            }
            if let Err(error) = join_output(slot) {
                first_error.get_or_insert(error);
            }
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

fn drain_output(stream: ChildStdout, maximum_bytes: u64) -> JoinHandle<OutputCapture> {
    thread::spawn(move || drain(stream, maximum_bytes))
}

fn drain_error(stream: ChildStderr, maximum_bytes: u64) -> JoinHandle<OutputCapture> {
    thread::spawn(move || drain(stream, maximum_bytes))
}

fn drain(mut stream: impl Read, maximum_bytes: u64) -> OutputCapture {
    let mut buffer = [0_u8; 8_192];
    let mut bytes = 0_u64;
    while let Ok(count) = stream.read(&mut buffer) {
        if count == 0 {
            break;
        }
        bytes = bytes.saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        if bytes > maximum_bytes {
            break;
        }
    }
    OutputCapture {
        bytes,
        overflow: bytes > maximum_bytes,
    }
}

fn join_output(slot: &mut ProcessSlot) -> Result<(), Error> {
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    for handle in slot.output.drain(..) {
        let output = finish_reader(handle, deadline)
            .map_err(|_| Error::adapter("The output reader stopped unexpectedly."))?;
        if output.overflow {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The process output exceeds the configured limit.",
            ));
        }
        let _ = output.bytes;
    }
    Ok(())
}

pub(crate) fn copy_seed(
    source: &Path,
    destination: &Path,
    maximum_bytes: u64,
) -> Result<(), Error> {
    if !source.is_dir() {
        return Err(Error::adapter("The seed World is not a directory."));
    }
    let mut pending = vec![(source.to_owned(), destination.to_owned())];
    let mut total_bytes = 0_u64;
    let mut entries = 0_u64;
    while let Some((current_source, current_destination)) = pending.pop() {
        for entry in fs::read_dir(current_source)? {
            let entry = entry?;
            entries += 1;
            if entries > 65_536 {
                return Err(Error::new(
                    ErrorCode::Bounds,
                    "The seed World has too many entries.",
                ));
            }
            let file_type = entry.file_type()?;
            let target = current_destination.join(entry.file_name());
            if file_type.is_symlink() {
                return Err(Error::adapter("The seed World contains a symbolic link."));
            }
            if file_type.is_dir() {
                fs::create_dir(&target)?;
                pending.push((entry.path(), target));
            } else if file_type.is_file() {
                let size = entry.metadata()?.len();
                total_bytes = total_bytes.checked_add(size).ok_or_else(|| {
                    Error::new(ErrorCode::Bounds, "The seed World size overflowed.")
                })?;
                if total_bytes > maximum_bytes {
                    return Err(Error::new(
                        ErrorCode::Bounds,
                        "The seed World exceeds the campaign byte limit.",
                    ));
                }
                fs::copy(entry.path(), target)?;
            } else {
                return Err(Error::adapter(
                    "The seed World contains an unsupported file type.",
                ));
            }
        }
    }
    Ok(())
}
