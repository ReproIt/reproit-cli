use reproit_capsule::CipherError;
use reproit_record::RecordError;
use reqwest::Method;
use thiserror::Error;

/// Why an engine operation failed.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Cipher(#[from] CipherError),
    #[error("invalid object name: {0}")]
    InvalidName(String),
    #[error("capture {0} not found")]
    NotFound(String),
    #[error("{0}")]
    Record(#[from] RecordError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("S3 request failed with status {status}: {message}")]
    S3 { status: u16, message: String },
    #[error("Repro It Cloud refused the request with status {status}: {message}")]
    Cloud { status: u16, message: String },
    /// Cloud refused the key or the org (401, 402, 403). See [`refusal`].
    #[error("{text}")]
    Refused { status: u16, text: String },
    #[error("Cloud has no {0} (404). Check [sink] cloud_url.")]
    NoRoute(String),
    #[error("cannot reach {host}: {cause}. Check the network and [sink] cloud_url.")]
    Unreachable { host: String, cause: String },
    /// A capture that never reached the sink: its write queue was full, or it was not valid.
    #[error("capture dropped: {0}")]
    Dropped(&'static str),
    #[error("HTTP transport error: {0}")]
    Transport(String),
}

/// A reqwest error never carries its URL, because a presigned URL holds a signature.
impl From<reqwest::Error> for EngineError {
    fn from(err: reqwest::Error) -> Self {
        Self::Transport(transport_text(err))
    }
}

/// The error with its cause, and with the fix when the host has no CA certificates, as in a
/// `-slim` image.
pub(crate) fn transport_text(err: reqwest::Error) -> String {
    let cause = root_cause(&err).map_or(String::new(), |cause| format!(": {cause}"));
    with_ca_fix(format!("{}{cause}", err.without_url()))
}

fn with_ca_fix(text: String) -> String {
    if !text.contains("No CA certificates were loaded") {
        return text;
    }
    let text = text.trim_end_matches('.');
    format!("{text}. Install the ca-certificates package on this host or in this image.")
}

/// The last source of a transport error: the DNS, refused, or TLS failure itself. The top
/// error only says that the request failed.
pub(crate) fn root_cause(err: &reqwest::Error) -> Option<String> {
    let mut source = std::error::Error::source(err)?;
    while let Some(next) = source.source() {
        source = next;
    }
    Some(source.to_string())
}

/// What a 401, 402, or 403 of the Cloud API means and what fixes it. `None` for another cause,
/// such as a 403 of a firewall in front of Cloud. `key_env` holds the API key, and `body` is
/// the reply.
pub(crate) fn refusal(
    status: u16,
    method: &Method,
    path: &str,
    body: &str,
    (cloud_url, key_env): (&str, &str),
) -> Option<String> {
    let upload =
        *method == Method::POST && matches!(path, "/v1/captures" | "/v1/captures/upload-url");
    let settings = format!("{cloud_url}/app/settings");
    Some(match status {
        401 => format!("{key_env} is invalid or revoked (401). Create a new key at {settings}."),
        402 => {
            let effect =
                if upload { "captures are not uploaded" } else { "Cloud refuses this call" };
            format!(
                "this org has no Team subscription (402), so {effect}. Subscribe at {settings}."
            )
        }
        403 if body.contains("scope of this API key") => {
            let scope = ["ci", "ingest"].into_iter();
            let scope = scope.clone().find(|s| body.contains(&format!("the {s} scope")))?;
            let read = *method == Method::GET && path.starts_with("/v1/captures");
            let report = path == "/v1/checks/report";
            match scope {
                "ci" if upload => "a ci key cannot upload captures (403). Use an ingest key in \
                                   production."
                    .to_owned(),
                "ingest" if read => {
                    "an ingest key cannot read captures (403). Use a ci key in CI.".to_owned()
                }
                "ingest" if report => {
                    "an ingest key cannot report check results (403). Use a ci key in CI."
                        .to_owned()
                }
                _ => format!(
                    "the {scope} key scope does not allow this call (403). Use an admin key."
                ),
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_host_without_ca_certificates_gets_the_fix() {
        let text = "builder error: No CA certificates were loaded from the system";
        let fixed = super::with_ca_fix(text.to_owned());
        assert_eq!(
            fixed,
            format!("{text}. Install the ca-certificates package on this host or in this image.")
        );
        assert_eq!(super::with_ca_fix("connection refused".to_owned()), "connection refused");
    }
}
