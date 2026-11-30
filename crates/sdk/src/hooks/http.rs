//! Outbound HTTP through `reqwest`. Replaces `reqwest::Client::execute` and
//! `RequestBuilder::send`, which also covers S3 requests signed with `SigV4`.
//!
//! The request (method, URL, headers, body) is the call. The response is
//! buffered and recorded. A request body above its limit is stored as a
//! digest only, which still matches in replay.

use reproit_record::limits::BODY_BYTES;
use reproit_record::{Body, Call};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::mode::{self, HookError};

/// A `reqwest` client whose requests are recorded and replayed.
#[derive(Clone, Debug, Default)]
pub struct Client {
    inner: reqwest::Client,
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
    #[error("http request failed: {0}")]
    Request(String),
    #[error("http status {0}")]
    Status(u16),
    #[error("reproit replay diverged: {0}")]
    Diverged(String),
}

/// A buffered response.
#[derive(Clone, Debug)]
pub struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn bytes(&self) -> &[u8] {
        &self.body
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.body
    }

    pub fn json<T: DeserializeOwned>(&self) -> Result<T, Error> {
        serde_json::from_slice(&self.body).map_err(|error| Error::Request(error.to_string()))
    }

    /// An error for a 4xx or 5xx status.
    pub fn error_for_status(self) -> Result<Response, Error> {
        if self.status >= 400 {
            Err(Error::Status(self.status))
        } else {
            Ok(self)
        }
    }
}

impl Client {
    pub fn new(inner: reqwest::Client) -> Client {
        Client { inner }
    }

    /// Starts a request. Finish it with `send` on the returned builder.
    pub fn request(&self, method: reqwest::Method, url: &str) -> RequestBuilder {
        RequestBuilder {
            client: self.clone(),
            inner: self.inner.request(method, url),
        }
    }

    pub async fn execute(&self, request: reqwest::Request) -> Result<Response, Error> {
        let call = call_of(&request);
        let live = || async {
            let response = self
                .inner
                .execute(request)
                .await
                .map_err(|error| json!(error.to_string()))?;
            let status = response.status().as_u16();
            let headers = header_pairs(response.headers());
            let bytes = response
                .bytes()
                .await
                .map_err(|error| json!(error.to_string()))?;
            let body = Body::capture(
                &bytes,
                find(&headers, "content-type").as_deref(),
                BODY_BYTES,
            );
            if body.is_digest_only() {
                mode::mark_incomplete("an outbound response body is above its limit");
            }
            let recorded = json!({ "status": status, "headers": headers, "body": body });
            // The app always gets the live bytes, also when only a digest is stored.
            Ok((
                recorded,
                Response {
                    status,
                    headers,
                    body: bytes.to_vec(),
                },
            ))
        };
        mode::effect_with(|| call, live, |recorded| response_of(&recorded))
            .await
            .map_err(|error| match error {
                HookError::Failed(value) => {
                    Error::Request(value.as_str().unwrap_or("failed").to_owned())
                }
                HookError::Diverged(reason) => Error::Diverged(reason),
            })
    }
}

/// A request in progress, like `reqwest::RequestBuilder`.
pub struct RequestBuilder {
    client: Client,
    inner: reqwest::RequestBuilder,
}

impl RequestBuilder {
    #[must_use]
    pub fn header(self, name: &str, value: &str) -> RequestBuilder {
        RequestBuilder {
            client: self.client,
            inner: self.inner.header(name, value),
        }
    }

    #[must_use]
    pub fn body(self, body: impl Into<reqwest::Body>) -> RequestBuilder {
        RequestBuilder {
            client: self.client,
            inner: self.inner.body(body),
        }
    }

    #[must_use]
    pub fn json(self, value: &Value) -> RequestBuilder {
        let bytes = serde_json::to_vec(value).unwrap_or_default();
        self.header("content-type", "application/json").body(bytes)
    }

    pub async fn send(self) -> Result<Response, Error> {
        let request = self
            .inner
            .build()
            .map_err(|error| Error::Request(error.to_string()))?;
        self.client.execute(request).await
    }
}

fn call_of(request: &reqwest::Request) -> Call {
    let headers = header_pairs(request.headers());
    let bytes = request
        .body()
        .and_then(reqwest::Body::as_bytes)
        .unwrap_or_default();
    let content_type = find(&headers, "content-type");
    Call::Http {
        method: request.method().to_string(),
        url: request.url().to_string(),
        headers,
        body: Body::capture(bytes, content_type.as_deref(), BODY_BYTES),
    }
}

/// The response that replay rebuilds from a recording.
fn response_of(result: &Value) -> Response {
    let status = result["status"]
        .as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .unwrap_or(0);
    let headers: Vec<(String, String)> =
        serde_json::from_value(result["headers"].clone()).unwrap_or_default();
    let body = serde_json::from_value::<Body>(result["body"].clone())
        .ok()
        .and_then(|body| body.to_bytes())
        .unwrap_or_default();
    Response {
        status,
        headers,
        body,
    }
}

fn header_pairs(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    pairs.sort();
    pairs
}

fn find(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}
