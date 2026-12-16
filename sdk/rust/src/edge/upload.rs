//! The Cloud upload. The redacted metadata comes from `reproit-capsule`, as in the engine.

use serde_json::{Value, json};

use super::{EdgeRecorder, SealedCapture};

/// How the SDK sends HTTP, so that it needs no dependency on the `worker` crate. Implement it
/// with `worker::Fetch`. Return `(status, body)`, or an error text without secrets.
// Workers futures are not `Send`, so the trait cannot promise it.
#[allow(async_fn_in_trait)]
pub trait Transport {
    /// # Errors
    /// The request could not be sent or the reply could not be read.
    async fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<(u16, Vec<u8>), String>;
}

impl EdgeRecorder {
    /// Uploads a sealed capture: `POST /v1/captures/upload-url` for a presigned URL, `PUT`
    /// of the sealed bytes to it, then `POST /v1/captures` with the redacted metadata. A
    /// 409 (the capture exists) is success. Pass it to `ctx.wait_until`, and ignore or log
    /// the error, because a failed upload must not fail the app.
    ///
    /// # Errors
    /// A request failed or Cloud or the bucket refused it. The text holds no URL or key.
    pub async fn upload(
        &self,
        sealed: SealedCapture,
        transport: &impl Transport,
    ) -> Result<(), String> {
        let auth = [
            ("authorization".to_owned(), format!("Bearer {}", self.api_key)),
            ("content-type".to_owned(), "application/json".to_owned()),
        ];
        let api = |path: &str, body: Value| (format!("{}{path}", self.cloud), body.to_string());
        let (url, body) =
            api("/v1/captures/upload-url", json!({"id": sealed.id, "size": sealed.bytes.len()}));
        let reply = send(transport, "POST", &url, &auth, body.into_bytes()).await?;
        let reply: Value = serde_json::from_slice(&reply).unwrap_or_default();
        let presigned = reply["url"].as_str().unwrap_or_default();
        if !(presigned.starts_with("https://") || presigned.starts_with("http://")) {
            return Err("the Cloud API gave no presigned URL".to_owned());
        }
        // The presigned URL holds a signature, so errors leave it out.
        send(transport, "PUT", presigned, &[], sealed.bytes).await?;
        let (url, body) = api("/v1/captures", sealed.metadata);
        send(transport, "POST", &url, &auth, body.into_bytes()).await.map(drop)
    }
}

async fn send(
    transport: &impl Transport,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let (status, reply) = transport
        .request(method, url, headers, body)
        .await
        .map_err(|e| format!("{method} {}: {e}", path_only(path)))?;
    match status {
        200..=299 | 409 => Ok(reply),
        _ => {
            let text: String = String::from_utf8_lossy(&reply).chars().take(300).collect();
            Err(format!("{method} {} answered {status}: {text}", path_only(path)))
        }
    }
}

/// The path of a URL, so that an error never carries a presigned host or signature.
fn path_only(url: &str) -> &str {
    url.split_once("://").map_or(url, |(_, rest)| rest.find('/').map_or("", |at| &rest[at..]))
}
