//! The Cloud upload. The redacted metadata comes from `reproit-capsule`, as in the engine.

use serde_json::{Value, json};

use super::{EdgeRecorder, SealedCapture};

/// How the SDK sends HTTP, so that it needs no dependency on the `worker` crate. Implement it
/// with `worker::Fetch`. Return `(status, body)`, or an error text without secrets. It must not
/// follow redirects (`RequestRedirect::Manual`), because the headers hold the API key.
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
    /// 409 from the Cloud API (the capture exists) is success, and ends the upload. Pass it to
    /// `ctx.wait_until` and log the error, because a failed upload must not fail the app.
    ///
    /// # Errors
    /// A request failed or Cloud or the bucket refused it. A 401, 402, or 403 from the Cloud API
    /// says what to do and can name the Cloud URL. Other texts hold the step and the HTTP status.
    /// No text holds a presigned URL, a key, or a reply body.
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
        let reply =
            self.send(transport, "upload-url", "POST", &url, &auth, body.into_bytes()).await?;
        let Some(reply) = reply else { return Ok(()) };
        let reply: Value = serde_json::from_slice(&reply).unwrap_or_default();
        let presigned = reply["url"].as_str().unwrap_or_default();
        if !(presigned.starts_with("https://") || presigned.starts_with("http://")) {
            return Err("upload-url: the Cloud API gave no presigned URL".to_owned());
        }
        self.send(transport, "PUT", "PUT", presigned, &[], sealed.bytes).await?;
        let (url, body) = api("/v1/captures", sealed.metadata);
        self.send(transport, "metadata", "POST", &url, &auth, body.into_bytes()).await.map(drop)
    }

    /// The reply body, or `None` when Cloud has the capture already. An error holds no URL (a
    /// presigned one is a credential) and no reply body, which can quote the signature.
    async fn send(
        &self,
        transport: &impl Transport,
        step: &str,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, String> {
        let (status, reply) = transport
            .request(method, url, headers, body)
            .await
            .map_err(|e| format!("{step}: {e}"))?;
        match status {
            200..=299 => Ok(Some(reply)),
            409 if step != "PUT" => Ok(None),
            // The presigned PUT goes to the bucket, so its 401 or 403 says nothing about the API key.
            401 if step != "PUT" => Err(format!(
                "REPROIT_API_KEY is invalid or revoked (401). Create a new key at {}/app/settings.",
                self.cloud
            )),
            402 if step != "PUT" => Err(format!(
                "this org has no Team subscription (402), so captures are not uploaded. \
                 Subscribe at {}/app/settings.",
                self.cloud
            )),
            403 if step != "PUT" => {
                Err("a ci key cannot upload captures (403). Use an ingest key in production."
                    .to_owned())
            }
            _ => Err(format!("{step}: HTTP {status}")),
        }
    }
}
