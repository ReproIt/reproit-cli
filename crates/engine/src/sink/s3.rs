//! S3-compatible object storage.

use std::time::{Duration, SystemTime};

use aws_sigv4::http_request::{
    PayloadChecksumKind, SignableBody, SignableRequest, SigningSettings, sign,
};
use aws_sigv4::sign::v4;
use reproit_record::config::Sink;

use super::SinkError;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// An unreachable sink fails fast, so a shutdown drain can spool in time.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const LIST_PAGES: usize = 1_000;

/// An S3-compatible bucket. Requests use path-style URLs and `SigV4` header
/// signing. Credentials come from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
/// and the optional `AWS_SESSION_TOKEN`.
pub struct S3Store {
    endpoint: String,
    bucket: String,
    prefix: String,
    region: String,
    credentials: aws_credential_types::Credentials,
    /// Made on first use: a blocking client must not be made or dropped on
    /// an async runtime thread, and the SDK opens the store during startup.
    client: std::sync::OnceLock<Result<reqwest::blocking::Client, String>>,
}

impl S3Store {
    pub(super) fn from_config(sink: &Sink) -> Result<S3Store, SinkError> {
        let (bucket, prefix) = sink
            .s3_location()
            .map_err(|error| SinkError::Config(error.to_string()))?;
        let region = sink.region.clone().unwrap_or_else(|| "us-east-1".into());
        let endpoint = sink
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let (Some(access), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY"))
        else {
            return Err(SinkError::Config(
                "S3 sink needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY".into(),
            ));
        };
        let credentials = aws_credential_types::Credentials::new(
            access,
            secret,
            env("AWS_SESSION_TOKEN"),
            None,
            "reproit",
        );
        Ok(S3Store {
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            bucket,
            prefix,
            region,
            credentials,
            client: std::sync::OnceLock::new(),
        })
    }

    fn object_url(&self, key: &str) -> String {
        let key = if self.prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{}/{key}", self.prefix)
        };
        format!("{}/{}/{key}", self.endpoint, self.bucket)
    }

    pub(super) fn get(&self, key: &str) -> Result<Option<Vec<u8>>, SinkError> {
        let url = self.object_url(key);
        let response = self.send("GET", &url, &[], key)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::checked("GET", key, response).map(Some)
    }

    pub(super) fn request(
        &self,
        method: &'static str,
        key: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, SinkError> {
        let url = self.object_url(key);
        let response = self.send(method, &url, body, key)?;
        Self::checked(method, key, response)
    }

    pub(super) fn list(&self, prefix: &str) -> Result<Vec<String>, SinkError> {
        let full_prefix = if self.prefix.is_empty() {
            prefix.to_owned()
        } else {
            format!("{}/{prefix}", self.prefix)
        };
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..LIST_PAGES {
            let mut url = format!(
                "{}/{}?list-type=2&prefix={}",
                self.endpoint,
                self.bucket,
                percent_encode(&full_prefix)
            );
            if let Some(token) = &token {
                url = format!("{url}&continuation-token={}", percent_encode(token));
            }
            let response = self.send("GET", &url, &[], prefix)?;
            let xml =
                String::from_utf8_lossy(&Self::checked("LIST", prefix, response)?).into_owned();
            let strip = self.prefix.len() + usize::from(!self.prefix.is_empty());
            keys.extend(
                xml_values(&xml, "Key")
                    .into_iter()
                    .map(|key| key.get(strip..).unwrap_or_default().to_owned()),
            );
            token = xml_values(&xml, "NextContinuationToken")
                .first()
                .map(|value| (*value).to_owned());
            if token.is_none() {
                return Ok(keys);
            }
        }
        Err(SinkError::S3 {
            method: "LIST",
            key: prefix.to_owned(),
            reason: format!("more than {LIST_PAGES} pages"),
        })
    }

    fn send(
        &self,
        method: &'static str,
        url: &str,
        body: &[u8],
        key: &str,
    ) -> Result<reqwest::blocking::Response, SinkError> {
        let error = |reason: String| SinkError::S3 {
            method,
            key: key.to_owned(),
            reason,
        };
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        let identity = self.credentials.clone().into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|e| error(e.to_string()))?
            .into();
        let signable =
            SignableRequest::new(method, url, std::iter::empty(), SignableBody::Bytes(body))
                .map_err(|e| error(e.to_string()))?;
        let (instructions, _) = sign(signable, &params)
            .map_err(|e| error(e.to_string()))?
            .into_parts();
        let method =
            reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| error(e.to_string()))?;
        let client = self
            .client
            .get_or_init(|| {
                reqwest::blocking::Client::builder()
                    .timeout(REQUEST_TIMEOUT)
                    .connect_timeout(CONNECT_TIMEOUT)
                    .build()
                    .map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(|e| error(e.clone()))?;
        let mut request = client.request(method, url).body(body.to_vec());
        for (name, value) in instructions.headers() {
            request = request.header(name, value);
        }
        request.send().map_err(|e| error(e.to_string()))
    }

    fn checked(
        method: &'static str,
        key: &str,
        response: reqwest::blocking::Response,
    ) -> Result<Vec<u8>, SinkError> {
        let status = response.status();
        let bytes = response.bytes().map_err(|e| SinkError::S3 {
            method,
            key: key.to_owned(),
            reason: e.to_string(),
        })?;
        if !status.is_success() {
            let text: String = String::from_utf8_lossy(&bytes).chars().take(300).collect();
            return Err(SinkError::S3 {
                method,
                key: key.to_owned(),
                reason: format!("status {status}: {text}"),
            });
        }
        Ok(bytes.to_vec())
    }
}

fn xml_values<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(open.as_str())
        .skip(1)
        .filter_map(|part| part.split_once(close.as_str()).map(|(value, _)| value))
        .collect()
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_keys_are_extracted() {
        let xml = "<a><Key>p/captures/1.json</Key><Key>p/captures/2.json</Key></a>";
        assert_eq!(xml_values(xml, "Key").len(), 2);
    }
}
