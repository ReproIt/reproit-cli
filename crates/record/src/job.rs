//! Background jobs: a queue message or a cron run in place of an inbound HTTP request.
//!
//! A shim sends a job as a `start` request with the method `JOB`, the target `/<name>`, the
//! metadata as headers, and the payload as the body. A capture holds the same data as a
//! [`JobTrigger`]. Captures from before the trigger keep it in the request, and every accessor
//! here reads both.

use serde::{Deserialize, Serialize};

use crate::{Body, Capture, RecordError};

/// The method of a job capture, in place of an HTTP method.
pub const JOB_METHOD: &str = "JOB";

const MAX_JOB_NAME_BYTES: usize = 256;

/// What started a background job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobTrigger {
    pub name: String,
    pub payload: Body,
    /// What the queue says about the message, such as its ID and attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metadata: Vec<(String, String)>,
}

impl JobTrigger {
    /// The payload and metadata share the size limit of one body.
    pub(crate) fn validate(&self, max_bytes: usize) -> Result<(), RecordError> {
        let name = &self.name;
        let long = name.len() > MAX_JOB_NAME_BYTES;
        if name.is_empty() || long || name.chars().any(char::is_control) {
            return Err(RecordError::invalid("job.name", name.clone()));
        }
        let metadata: usize = self.metadata.iter().map(|(k, v)| k.len() + v.len()).sum();
        RecordError::check_size("job", self.payload.len() + metadata, max_bytes)?;
        self.payload.to_bytes().map(drop)
    }
}

impl Capture {
    /// True for a job capture: replay starts the app and waits for the job, with no request.
    #[must_use]
    pub fn is_job(&self) -> bool {
        self.request.method == JOB_METHOD
    }

    /// The job name, for a job capture.
    #[must_use]
    pub fn job_name(&self) -> Option<&str> {
        let target = &self.request.target;
        self.is_job().then(|| target.strip_prefix('/').unwrap_or(target))
    }

    /// The headers and body of the request, or the metadata and payload of the job.
    #[must_use]
    pub fn inbound(&self) -> (&[(String, String)], &Body) {
        match &self.job {
            Some(job) => (&job.metadata, &job.payload),
            None => (&self.request.headers, &self.request.body),
        }
    }

    /// What failed, for people and for grouping: `GET /orders` without the query, or `job:charge`.
    #[must_use]
    pub fn route(&self) -> String {
        let path = self.request.target.split('?').next().unwrap_or_default();
        self.job_name()
            .map_or_else(|| format!("{} {path}", self.request.method), |name| format!("job:{name}"))
    }

    /// Moves the metadata and payload of a `JOB` request into `job`.
    pub fn split_job(&mut self) {
        if let Some(name) = self.job_name().map(str::to_owned) {
            let metadata = std::mem::take(&mut self.request.headers);
            let payload = std::mem::take(&mut self.request.body);
            self.job = Some(JobTrigger { name, payload, metadata });
        }
    }

    /// The reverse of [`Self::split_job`], for code that treats a job as a request.
    pub fn merge_job(&mut self) {
        if let Some(job) = self.job.take() {
            self.request.headers = job.metadata;
            self.request.body = job.payload;
        }
    }

    /// A trigger belongs to a `JOB` request with the same name and nothing else in it.
    pub(crate) fn validate_job(&self, max_bytes: usize) -> Result<(), RecordError> {
        let Some(job) = &self.job else { return Ok(()) };
        let empty = self.request.headers.is_empty() && self.request.body.is_empty();
        if self.job_name() != Some(&job.name) || !empty {
            return Err(RecordError::invalid("job", job.name.clone()));
        }
        job.validate(max_bytes)
    }
}
