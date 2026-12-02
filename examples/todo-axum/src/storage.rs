use std::error::Error;
use std::fmt::{self, Display};
use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PayloadChecksumKind, SignableBody, SignableRequest, SigningParams, SigningSettings, sign,
};
use aws_sigv4::sign::v4;
use reproit::http::{Client, Response};
use reqwest::Method;

use crate::clock;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const SIGNING_SERVICE: &str = "s3";

#[derive(Debug)]
pub enum StorageError {
    Sign(String),
    Http(reproit::http::Error),
}

impl Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sign(message) => write!(f, "sigv4 signing failed: {message}"),
            Self::Http(err) => write!(f, "s3 request failed: {err}"),
        }
    }
}

impl Error for StorageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Sign(_) => None,
            Self::Http(err) => Some(err),
        }
    }
}

impl From<reproit::http::Error> for StorageError {
    fn from(err: reproit::http::Error) -> Self {
        Self::Http(err)
    }
}

/// S3 over path-style URLs (`endpoint/bucket/key`) with `SigV4` header
/// signing. Presigned URLs are not used, so every request carries its own
/// signature computed at send time.
#[derive(Clone)]
pub struct Storage {
    http: Client,
    endpoint: String,
    bucket: String,
    region: String,
    credentials: Credentials,
}

impl Storage {
    pub fn new(
        endpoint: &str,
        bucket: &str,
        region: &str,
        access_key: &str,
        secret_key: &str,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: Client::from(
                reqwest::Client::builder()
                    .timeout(REQUEST_TIMEOUT)
                    .build()?,
            ),
            endpoint: endpoint.to_owned(),
            bucket: bucket.to_owned(),
            region: region.to_owned(),
            credentials: Credentials::new(access_key, secret_key, None, None, "todo-env"),
        })
    }

    /// A 409 means the bucket already exists, which is the normal case on restart.
    pub async fn create_bucket(&self) -> Result<(), StorageError> {
        let url = format!("{}/{}", self.endpoint, self.bucket);
        let response = self.send(Method::PUT, &url, Vec::new()).await?;
        if response.status() == 409 {
            return Ok(());
        }
        response.error_for_status()?;
        Ok(())
    }

    pub async fn put(&self, key: &str, body: Vec<u8>) -> Result<(), StorageError> {
        let url = self.object_url(key);
        self.send(Method::PUT, &url, body)
            .await?
            .error_for_status()?;
        Ok(())
    }

    pub async fn get(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        let url = self.object_url(key);
        let response = self
            .send(Method::GET, &url, Vec::new())
            .await?
            .error_for_status()?;
        Ok(response.into_bytes())
    }

    fn object_url(&self, key: &str) -> String {
        format!("{}/{}/{key}", self.endpoint, self.bucket)
    }

    async fn send(
        &self,
        method: Method,
        url: &str,
        body: Vec<u8>,
    ) -> Result<Response, StorageError> {
        let headers = self.signed_headers(method.as_str(), url, &body)?;
        let mut request = self.http.request(method, url).body(body);
        for (name, value) in headers {
            request = request.header(&name, &value);
        }
        Ok(request.send().await?)
    }

    fn signed_headers(
        &self,
        method: &str,
        url: &str,
        body: &[u8],
    ) -> Result<Vec<(String, String)>, StorageError> {
        // S3 requires the payload hash header, so the checksum mode is explicit.
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        let identity = self.credentials.clone().into();
        let params: SigningParams<'_> = v4::SigningParams::builder()
            .identity(&identity)
            .region(self.region.as_str())
            .name(SIGNING_SERVICE)
            .time(SystemTime::from(clock::now()))
            .settings(settings)
            .build()
            .map_err(|err| StorageError::Sign(err.to_string()))?
            .into();
        let request = SignableRequest::new(
            method,
            url,
            std::iter::empty::<(&str, &str)>(),
            SignableBody::Bytes(body),
        )
        .map_err(|err| StorageError::Sign(err.to_string()))?;
        let output = sign(request, &params).map_err(|err| StorageError::Sign(err.to_string()))?;
        let (instructions, _signature) = output.into_parts();
        Ok(instructions
            .headers()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect())
    }
}
