//! S3-compatible object storage, and the AWS credential chain.

use std::time::SystemTime;

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PayloadChecksumKind, SignableBody, SignableRequest, SigningSettings, sign,
};
use aws_sigv4::sign::v4;
use reproit_record::config::{Sink, SinkLocation};

use super::http::{
    self, Cached, Env, Expiring, OBJECT_BYTES, Response, credential, encode, http_url, object_name,
    relative, xml_values,
};
use super::{Page, Remote, SinkError};
use reqwest::Method;

/// An S3-compatible bucket. Requests use path-style URLs and `SigV4` header
/// signing.
pub struct S3Store {
    endpoint: String,
    bucket: String,
    prefix: String,
    region: String,
    env: Env,
    credentials: Cached<Credentials>,
}

impl S3Store {
    pub(super) fn from_config(sink: &Sink, env: Env) -> Result<S3Store, SinkError> {
        let Ok(SinkLocation::S3 { bucket, prefix }) = sink.location() else {
            return Err(SinkError::Config(format!("[sink] url {:?}", sink.url)));
        };
        let region = (sink.region.clone())
            .or_else(|| env("AWS_REGION"))
            .or_else(|| env("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| "us-east-1".into());
        let endpoint = match &sink.endpoint {
            Some(endpoint) => http_url("[sink] endpoint", endpoint).map_err(SinkError::Config)?,
            None => format!("https://s3.{region}.amazonaws.com"),
        };
        Ok(S3Store {
            endpoint,
            bucket,
            prefix,
            region,
            env,
            credentials: Cached::new(),
        })
    }
}

impl Remote for S3Store {
    fn sink(&self) -> &'static str {
        "S3"
    }

    fn object(&self, method: &Method, key: &str, body: &[u8]) -> Response {
        let name = encode(&object_name(&self.prefix, key), true);
        self.send(
            method,
            &format!("{}/{}/{name}", self.endpoint, self.bucket),
            body,
        )
    }

    fn page(&self, prefix: &str, token: Option<&str>) -> Result<Page, SinkError> {
        let full_prefix = encode(&object_name(&self.prefix, prefix), false);
        let mut url = format!(
            "{}/{}?list-type=2&prefix={full_prefix}",
            self.endpoint, self.bucket
        );
        if let Some(token) = token {
            url = format!("{url}&continuation-token={}", encode(token, false));
        }
        let page = http::checked("S3", "LIST", prefix, self.send(&Method::GET, &url, &[]))?;
        let xml = String::from_utf8_lossy(&page);
        let next = xml_values(&xml, "NextContinuationToken").into_iter().next();
        Ok((relative(&self.prefix, xml_values(&xml, "Key")), next))
    }
}

impl S3Store {
    fn send(&self, method: &Method, url: &str, body: &[u8]) -> Response {
        let credentials = self
            .credentials
            .get(|| aws_credentials(&self.env, &self.region))
            .map_err(|e| e.to_string())?;
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        let identity = credentials.into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|e| e.to_string())?
            .into();
        let signable = SignableRequest::new(
            method.as_str(),
            url,
            std::iter::empty(),
            SignableBody::Bytes(body),
        )
        .map_err(|e| e.to_string())?;
        let (instructions, _) = sign(signable, &params)
            .map_err(|e| e.to_string())?
            .into_parts();
        let mut request = http::client()?
            .request(method.clone(), url)
            .body(body.to_vec());
        for (name, value) in instructions.headers() {
            request = request.header(name, value);
        }
        http::send(request, OBJECT_BYTES)
    }
}

/// The AWS default chain, in the order of the AWS SDKs: environment
/// variables, the shared credentials file, web identity, the ECS container
/// endpoint, and EC2 `IMDSv2`.
fn aws_credentials(env: &Env, region: &str) -> Result<Expiring<Credentials>, SinkError> {
    let fail = |reason: String| SinkError::Credentials(format!("AWS: {reason}"));
    if let (Some(id), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return issue(id, secret, env("AWS_SESSION_TOKEN"), None).map_err(fail);
    }
    if let Some(found) = profile(env).map_err(fail)? {
        return Ok(found);
    }
    if let (Some(file), Some(role)) = (env("AWS_WEB_IDENTITY_TOKEN_FILE"), env("AWS_ROLE_ARN")) {
        return web_identity(env, &file, &role, region).map_err(fail);
    }
    let ecs = match (
        env("AWS_CONTAINER_CREDENTIALS_FULL_URI"),
        env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"),
    ) {
        (Some(full), _) => Some(http_url("AWS_CONTAINER_CREDENTIALS_FULL_URI", &full)),
        (None, Some(path)) if path.starts_with('/') => {
            Some(Ok(format!("http://169.254.170.2{path}")))
        }
        (None, Some(_)) => Some(Err(
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI is not a path".into()
        )),
        (None, None) => None,
    };
    if let Some(url) = ecs {
        return ecs_credentials(env, &url.map_err(fail)?).map_err(fail);
    }
    if env("AWS_EC2_METADATA_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return Err(fail(
            "no credentials in the environment, a profile, or ECS".into(),
        ));
    }
    imds(env).map_err(|e| fail(format!("no credentials found (EC2 IMDS: {e})")))
}

fn issue(
    id: String,
    secret: String,
    token: Option<String>,
    expiration: Option<&str>,
) -> Result<Expiring<Credentials>, String> {
    if id.is_empty() || secret.is_empty() || token.as_ref().is_some_and(String::is_empty) {
        return Err("the credentials are incomplete".into());
    }
    let expiry = match expiration {
        Some(text) => Some(http::parse_utc(text).ok_or("the expiration is not a UTC time")?),
        None => None,
    };
    Ok((
        Credentials::new(id, secret, token, expiry, "reproit"),
        expiry,
    ))
}

/// Static keys from the shared credentials file. Other profile kinds (SSO,
/// role chains) are not read.
fn profile(env: &Env) -> Result<Option<Expiring<Credentials>>, String> {
    let file = env("AWS_SHARED_CREDENTIALS_FILE").or_else(|| {
        let home = env("HOME").or_else(|| env("USERPROFILE"))?;
        Some(format!("{home}/.aws/credentials"))
    });
    let Some(text) = file.filter(|f| std::path::Path::new(f).is_file()) else {
        return Ok(None);
    };
    let text = http::read_small(&text)?;
    let wanted = env("AWS_PROFILE").unwrap_or_else(|| "default".into());
    let mut section = String::new();
    let mut values = std::collections::HashMap::new();
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            name.trim().clone_into(&mut section);
        } else if section == wanted
            && let Some((key, value)) = line.split_once('=')
        {
            values.insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    let mut take = |key: &str| values.remove(key);
    match (take("aws_access_key_id"), take("aws_secret_access_key")) {
        (Some(id), Some(secret)) => issue(id, secret, take("aws_session_token"), None).map(Some),
        _ => Ok(None),
    }
}

/// EKS: trade the service account token for role credentials at STS.
fn web_identity(
    env: &Env,
    file: &str,
    role: &str,
    region: &str,
) -> Result<Expiring<Credentials>, String> {
    let token = http::read_small(file)?;
    let sts = match env("AWS_ENDPOINT_URL_STS") {
        Some(url) => http_url("AWS_ENDPOINT_URL_STS", &url)?,
        None => format!("https://sts.{region}.amazonaws.com"),
    };
    let session = env("AWS_ROLE_SESSION_NAME").unwrap_or_else(|| "reproit".into());
    let form = format!(
        "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleArn={}&RoleSessionName={}\
         &WebIdentityToken={}",
        encode(role, false),
        encode(&session, false),
        encode(token.trim(), false)
    );
    let request = http::client()?
        .post(format!("{sts}/"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form);
    let body = credential(request)?;
    let xml = String::from_utf8_lossy(&body);
    let one = |tag| xml_values(&xml, tag).into_iter().next().unwrap_or_default();
    let expiration = one("Expiration");
    let (id, secret) = (one("AccessKeyId"), one("SecretAccessKey"));
    issue(id, secret, Some(one("SessionToken")), Some(&expiration))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct JsonCredentials {
    access_key_id: String,
    secret_access_key: String,
    token: String,
    expiration: String,
}

fn json_credentials(body: &[u8]) -> Result<Expiring<Credentials>, String> {
    let json: JsonCredentials =
        serde_json::from_slice(body).map_err(|_| "the credential response is not valid")?;
    let expiration = json.expiration;
    issue(
        json.access_key_id,
        json.secret_access_key,
        Some(json.token),
        Some(&expiration),
    )
}

/// ECS and EKS Pod Identity: the container credentials endpoint.
fn ecs_credentials(env: &Env, url: &str) -> Result<Expiring<Credentials>, String> {
    let token = match env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
        Some(file) => Some(http::read_small(&file)?.trim().to_owned()),
        None => env("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
    };
    let mut request = http::client()?.get(url);
    if let Some(token) = token {
        request = request.header("authorization", token);
    }
    json_credentials(&credential(request)?)
}

/// EC2 `IMDSv2`: a session token first, then the credentials of the role.
fn imds(env: &Env) -> Result<Expiring<Credentials>, String> {
    let base = match env("AWS_EC2_METADATA_SERVICE_ENDPOINT") {
        Some(url) => http_url("AWS_EC2_METADATA_SERVICE_ENDPOINT", &url)?,
        None => "http://169.254.169.254".into(),
    };
    let client = http::client()?;
    let token = credential(
        client
            .put(format!("{base}/latest/api/token"))
            .header("x-aws-ec2-metadata-token-ttl-seconds", "21600"),
    )?;
    let token = String::from_utf8(token).map_err(|_| "the IMDS token is not text")?;
    let roles_url = format!("{base}/latest/meta-data/iam/security-credentials/");
    let get = |url: String| credential(client.get(url).header("x-aws-ec2-metadata-token", &token));
    let roles = String::from_utf8(get(roles_url.clone())?).unwrap_or_default();
    let role = roles.lines().next().unwrap_or_default().trim();
    if role.is_empty()
        || !role
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+=,.@_-".contains(&b))
    {
        return Err("the instance has no valid IAM role".into());
    }
    json_credentials(&get(format!("{roles_url}{role}"))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Store;
    use crate::sink::http::stub::{self, Stub};
    use reproit_record::config::SinkKind;

    const CREDS: &str = r#"{"Code":"Success","AccessKeyId":"KEYFROMSTUB","SecretAccessKey":"s",
        "Token":"session-token","Expiration":"2099-01-01T00:00:00Z"}"#;

    fn store(stub: &Stub, env: &[(&str, &str)]) -> Store {
        let sink = Sink {
            kind: SinkKind::S3,
            url: "s3://bucket/prefix".into(),
            endpoint: Some(stub.url.clone()),
            region: None,
        };
        Store::S3(S3Store::from_config(&sink, stub::env(env)).unwrap())
    }

    fn signed_with(stub: &Stub, key_id: &str) {
        let puts = stub.requests("put /bucket/prefix/captures/a.json");
        assert_eq!(puts.len(), 1, "{:?}", stub.heads);
        assert!(puts[0].contains(&format!("credential={}/", key_id.to_lowercase())));
        assert!(puts[0].contains("x-amz-security-token: session-token"));
    }

    #[test]
    fn environment_keys_sign_requests() {
        let stub = stub::serve(|_| (200, String::new()));
        let env = [
            ("AWS_ACCESS_KEY_ID", "ENVKEY"),
            ("AWS_SECRET_ACCESS_KEY", "s"),
            ("AWS_SESSION_TOKEN", "session-token"),
        ];
        store(&stub, &env).put("captures/a.json", b"{}").unwrap();
        signed_with(&stub, "ENVKEY");
    }

    #[test]
    fn ecs_endpoint_gives_credentials_with_its_token() {
        let stub =
            stub::serve(|line| (200, if line.contains("/creds") { CREDS } else { "" }.into()));
        let full = format!("{}/creds", stub.url);
        let env = [
            ("AWS_CONTAINER_CREDENTIALS_FULL_URI", full.as_str()),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN", "ecs-auth"),
        ];
        store(&stub, &env).put("captures/a.json", b"{}").unwrap();
        assert!(stub.requests("get /creds")[0].contains("authorization: ecs-auth"));
        signed_with(&stub, "KEYFROMSTUB");
    }

    #[test]
    fn imds_v2_sends_the_session_token() {
        let stub = stub::serve(|line| match line.split(' ').nth(1).unwrap_or_default() {
            "/latest/api/token" => (200, "imds-token".into()),
            "/latest/meta-data/iam/security-credentials/" => (200, "app-role\n".into()),
            "/latest/meta-data/iam/security-credentials/app-role" => (200, CREDS.into()),
            _ => (200, String::new()),
        });
        let env = [("AWS_EC2_METADATA_SERVICE_ENDPOINT", stub.url.as_str())];
        store(&stub, &env).put("captures/a.json", b"{}").unwrap();
        let token_put = stub.requests("put /latest/api/token");
        assert!(token_put[0].contains("x-aws-ec2-metadata-token-ttl-seconds: 21600"));
        let gets = stub.requests("get /latest/meta-data/");
        assert_eq!(gets.len(), 2);
        assert!(
            gets.iter()
                .all(|g| g.contains("x-aws-ec2-metadata-token: imds-token"))
        );
        signed_with(&stub, "KEYFROMSTUB");
    }

    #[test]
    fn web_identity_and_profile_give_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "jwt-from-eks\n").unwrap();
        let sts = "<AssumeRoleWithWebIdentityResult><Credentials><SessionToken>session-token\
            </SessionToken><SecretAccessKey>s</SecretAccessKey><Expiration>2099-01-01T00:00:00Z\
            </Expiration><AccessKeyId>STSKEY</AccessKeyId></Credentials>";
        let sts = sts.replace("\n            ", "");
        let stub = stub::serve(move |line| {
            (
                200,
                if line.starts_with("POST") {
                    sts.clone()
                } else {
                    String::new()
                },
            )
        });
        let env = [
            ("AWS_WEB_IDENTITY_TOKEN_FILE", token_file.to_str().unwrap()),
            ("AWS_ROLE_ARN", "arn:aws:iam::1:role/app"),
            ("AWS_ENDPOINT_URL_STS", stub.url.as_str()),
        ];
        store(&stub, &env).put("captures/a.json", b"{}").unwrap();
        let assume = &stub.requests("post /")[0];
        assert!(assume.contains("webidentitytoken=jwt-from-eks"));
        assert!(assume.contains("rolearn=arn%3aaws%3aiam%3a%3a1%3arole%2fapp"));
        signed_with(&stub, "STSKEY");

        let file = dir.path().join("credentials");
        let text = "[default]\naws_access_key_id = WRONG\n[ci]\naws_access_key_id = PROFILEKEY\n\
            aws_secret_access_key = s\naws_session_token = session-token\n";
        std::fs::write(&file, text).unwrap();
        let stub = stub::serve(|_| (200, String::new()));
        let env = [
            ("AWS_SHARED_CREDENTIALS_FILE", file.to_str().unwrap()),
            ("AWS_PROFILE", "ci"),
        ];
        store(&stub, &env).put("captures/a.json", b"{}").unwrap();
        signed_with(&stub, "PROFILEKEY");
    }

    #[test]
    fn missing_credentials_fail_without_a_secret_in_the_error() {
        let stub = stub::serve(|_| (500, "AKIASECRET".into()));
        let env = [("AWS_EC2_METADATA_SERVICE_ENDPOINT", stub.url.as_str())];
        let error = store(&stub, &env)
            .put("captures/a.json", b"{}")
            .unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("status 500") && !text.contains("AKIASECRET"),
            "{text}"
        );
    }
}
