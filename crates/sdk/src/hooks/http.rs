//! Outbound HTTP through `reqwest`. Replaces `reqwest::Client`,
//! `reqwest::Response`, and `reqwest::get`, with the same method names. It
//! also covers S3 requests signed with `SigV4`.
//!
//! The request (method, URL, headers, body) is the call. The response is
//! buffered and recorded. A request body above its limit is stored as a
//! digest only, which still matches in replay.

use std::future::{Ready, ready};
use std::time::Duration;

use axum::body::Bytes;
use reproit_record::limits::BODY_BYTES;
use reproit_record::{Body, Call};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{IntoUrl, Method, StatusCode};
use serde::Serialize;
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
    /// A status that is not valid HTTP (a broken recording) is 500.
    pub fn status(&self) -> StatusCode {
        StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.body
    }

    /// The body is already read, so the `async` forms of `reqwest` return at once.
    pub fn bytes(self) -> Ready<Result<Bytes, Error>> {
        ready(Ok(Bytes::from(self.body)))
    }

    pub fn text(self) -> Ready<Result<String, Error>> {
        ready(Ok(String::from_utf8_lossy(&self.body).into_owned()))
    }

    pub fn json<T: DeserializeOwned>(self) -> Ready<Result<T, Error>> {
        ready(serde_json::from_slice(&self.body).map_err(|error| Error::Request(error.to_string())))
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

/// A configured `reqwest` client, for example one with timeouts.
impl From<reqwest::Client> for Client {
    fn from(inner: reqwest::Client) -> Client {
        Client { inner }
    }
}

impl Client {
    /// As `reqwest::Client::new`, so `init` can change only the path.
    pub fn new() -> Client {
        Client::default()
    }

    pub fn builder() -> ClientBuilder {
        ClientBuilder(reqwest::Client::builder())
    }

    /// Starts a request. Finish it with `send` on the returned builder.
    pub fn request(&self, method: Method, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder {
            client: self.clone(),
            inner: self.inner.request(method, url),
        }
    }

    pub fn get(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::GET, url)
    }

    pub fn post(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::POST, url)
    }

    pub fn put(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::PUT, url)
    }

    pub fn patch(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::PATCH, url)
    }

    pub fn delete(&self, url: impl IntoUrl) -> RequestBuilder {
        self.request(Method::DELETE, url)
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

/// `reqwest::get`: one GET with a default client.
pub async fn get(url: impl IntoUrl) -> Result<Response, Error> {
    Client::default().get(url).send().await
}

/// Client settings, like `reqwest::ClientBuilder`.
pub struct ClientBuilder(reqwest::ClientBuilder);

impl ClientBuilder {
    #[must_use]
    pub fn timeout(self, timeout: Duration) -> ClientBuilder {
        ClientBuilder(self.0.timeout(timeout))
    }

    #[must_use]
    pub fn connect_timeout(self, timeout: Duration) -> ClientBuilder {
        ClientBuilder(self.0.connect_timeout(timeout))
    }

    pub fn build(self) -> Result<Client, Error> {
        let inner = self
            .0
            .build()
            .map_err(|error| Error::Request(error.to_string()))?;
        Ok(Client { inner })
    }
}

/// A request in progress, like `reqwest::RequestBuilder`.
pub struct RequestBuilder {
    client: Client,
    inner: reqwest::RequestBuilder,
}

impl RequestBuilder {
    #[must_use]
    pub fn header<K, V>(self, name: K, value: V) -> RequestBuilder
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<axum::http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<axum::http::Error>,
    {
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
    pub fn json<T: Serialize + ?Sized>(self, value: &T) -> RequestBuilder {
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
