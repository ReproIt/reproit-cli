//! Failure notices to Slack, Linear, or Jira after a capture is in the sink. They fail open:
//! they run in the background with a timeout and a bound on posts in flight, and errors count.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reproit_record::Capture;
use reqwest::{Client, RequestBuilder};
use serde_json::json;
use tokio::sync::Semaphore;

use crate::{EngineError, Recorder, Redactor};

/// Posts in flight at once. A burst of failures beyond this drops notices, not memory.
const MAX_POSTS: usize = 8;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CHARS: usize = 1_000;

/// Where a notice goes: a Slack incoming webhook, a Linear GraphQL `issueCreate`, or a Jira
/// REST v2 issue with basic auth. There is no `Debug`, so that no log can show a secret.
pub enum Target {
    Slack { webhook: String },
    Linear { url: String, api_key: String, team_id: String },
    Jira { url: String, project: String, email: String, token: String },
}

impl Target {
    fn request(&self, client: &Client, title: &str, text: &str) -> RequestBuilder {
        let (builder, body) = match self {
            Self::Slack { webhook } => (client.post(webhook), json!({"text": text})),
            Self::Linear { url, api_key, team_id } => (
                client.post(url).header("authorization", api_key),
                json!({"query": "mutation($input: IssueCreateInput!) { issueCreate(input: $input) \
                    { success } }", "variables": {"input":
                    {"teamId": team_id, "title": title, "description": text}}}),
            ),
            Self::Jira { url, project, email, token } => (
                client
                    .post(format!("{}/rest/api/2/issue", url.trim_end_matches('/')))
                    .basic_auth(email, Some(token)),
                json!({"fields": {"project": {"key": project}, "summary": title,
                    "description": text, "issuetype": {"name": "Bug"}}}),
            ),
        };
        builder.header("content-type", "application/json").body(body.to_string())
    }
}

pub struct Notifier {
    targets: Vec<Target>,
    redactor: Arc<Redactor>,
    client: Client,
    slots: Arc<Semaphore>,
    errors: AtomicU64,
}

impl Notifier {
    /// Sends notices for the saved captures of `to`, with its redactor. `None` without targets.
    /// # Errors
    /// The HTTP client cannot be built (TLS setup).
    pub fn attach(to: &Recorder, targets: Vec<Target>) -> Result<Option<Arc<Self>>, EngineError> {
        let client = Client::builder().connect_timeout(TIMEOUT).timeout(TIMEOUT).build();
        let client = client.map_err(|e| EngineError::Transport(e.to_string()))?;
        let slots = Arc::new(Semaphore::new(MAX_POSTS));
        if targets.is_empty() {
            return Ok(None);
        }
        let redactor = Arc::clone(&to.redactor);
        let this = Arc::new(Self { targets, redactor, client, slots, errors: AtomicU64::new(0) });
        to.set_notifier(Arc::clone(&this));
        Ok(Some(this))
    }

    /// The notices that failed or were dropped.
    #[must_use]
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Posts a notice for a saved capture to every target in the background. It never waits.
    pub fn notify(self: &Arc<Self>, capture: &Capture) {
        let (title, text) = message(&self.redactor, capture);
        for target in &self.targets {
            let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() else {
                self.failed("too many notices in flight");
                continue;
            };
            let (this, request) = (Arc::clone(self), target.request(&self.client, &title, &text));
            // The recorder calls this from its write task, so a runtime is always present.
            tokio::spawn(async move {
                // The error text can hold the URL, which can be secret, so it is not shown.
                if let Err(e) = request.send().await.and_then(reqwest::Response::error_for_status) {
                    this.failed(&e.status().map_or("no reply".into(), |s| s.to_string()));
                }
                drop(slot);
            });
        }
    }

    /// Waits until the notices in flight are sent or failed, at most one post timeout, so that
    /// a proxy that exits right after a capture still sends its notice.
    pub async fn drain(&self) {
        let all = u32::try_from(MAX_POSTS).unwrap_or(u32::MAX);
        let _ = tokio::time::timeout(TIMEOUT, self.slots.acquire_many(all)).await;
    }

    fn failed(&self, why: &str) {
        if self.errors.fetch_add(1, Ordering::Relaxed) == 0 {
            eprintln!("reproit: a failure notice was not sent: {why} (later errors are counted)");
        }
    }
}

/// The title and text of a notice: method, path without the query, status, error, and
/// the replay command. It holds no body and no header, and the redactor masks secret patterns.
fn message(redactor: &Redactor, capture: &Capture) -> (String, String) {
    let (request, outcome) = (&capture.request, &capture.outcome);
    let path = request.target.split('?').next().unwrap_or_default();
    let mut title = format!("{} {path} failed with status {}", request.method, outcome.status);
    let mut error = outcome.error.as_ref().map_or("no unhandled exception".to_owned(), |e| {
        format!("{}: {} at {}", e.kind, e.message, e.frame.as_deref().unwrap_or("unknown frame"))
    });
    // Redact before the cut, so that a cut cannot break a secret out of its pattern.
    redactor.text(&mut title);
    redactor.text(&mut error);
    let title = format!("reproit: {}", title.chars().take(MAX_CHARS).collect::<String>());
    let error: String = error.chars().take(MAX_CHARS).collect();
    let text = format!("{title}\nError: {error}\nReplay it: reproit {}", capture.id);
    (title, text)
}
