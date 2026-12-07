//! S3-compatible object storage, and the AWS credential chain.

use std::time::SystemTime;

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{PayloadChecksumKind, SignableBody, SignableRequest};
use aws_sigv4::http_request::{SigningSettings, sign};
use aws_sigv4::sign::v4;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reproit_record::config::Sink;
use reqwest::Method;
use serde_json::Value;

use super::http::{self, Cached, Env, Expiring, Response, credential, encode, http_url, param};
use super::http::{Fetched, env_url, xml_values};
use super::{Opened, Page, Remote};

type Found = Fetched<Credentials>;

/// An S3-compatible bucket. Requests use path-style URLs, also on AWS, so
/// a bucket name with a dot still matches the TLS certificate. They use
/// `SigV4` header signing.
struct S3Store {
    bucket_url: String,
    region: String,
    credentials: Cached<Credentials>,
}

pub(super) fn open(sink: &Sink, bucket: &str, env: Env) -> Opened {
    let region = sink.region.clone().or_else(|| env("AWS_REGION"));
    let region = region.or_else(|| env("AWS_DEFAULT_REGION"));
    let region = region.unwrap_or_else(|| "us-east-1".into());
    let (names, aws) = (["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"], "https://s3.");
    let aws = format!("{aws}{region}.amazonaws.com");
    let (endpoint, origin) = http::endpoint(sink, &env, &names, &aws)?;
    let bucket_url = format!("{endpoint}/{bucket}");
    let credentials = Cached::new("AWS", env);
    let store = S3Store {
        bucket_url: bucket_url.clone(),
        region,
        credentials,
    };
    Ok((Box::new(store), (bucket_url, origin)))
}

impl S3Store {
    /// Signs `headers` too, so a store cannot take them off.
    fn send(&self, method: &Method, url: &str, body: &[u8], headers: &[(&str, &str)]) -> Response {
        let fetch = |env: &Env| aws_credentials(env, &self.region);
        let identity = self.credentials.get(fetch)?.into();
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        let params = v4::SigningParams::builder().identity(&identity);
        let params = params.region(&self.region).name("s3").settings(settings);
        let params = params.time(SystemTime::now()).build();
        let params = params.map_err(|e| e.to_string())?;
        let signable = SignableBody::Bytes(body);
        let signable =
            SignableRequest::new(method.as_str(), url, headers.iter().copied(), signable);
        let signed = sign(signable.map_err(|e| e.to_string())?, &params.into());
        let (instructions, _) = signed.map_err(|e| e.to_string())?.into_parts();
        let request = http::client()?.request(method.clone(), url);
        let signed = instructions.headers().chain(headers.iter().copied());
        let request = signed.fold(request, |r, (n, v)| r.header(n, v));
        http::send(request.body(body.to_vec()), http::OBJECT_BYTES)
    }
}

impl Remote for S3Store {
    fn object(&self, method: &Method, name: &str, body: &[u8]) -> Response {
        let url = format!("{}/{}", self.bucket_url, encode(name, true));
        self.send(method, &url, body, &[])
    }

    fn list(&self, prefix: &str, token: Option<&str>) -> Response {
        let (prefix, token) = (encode(prefix, false), param("continuation-token", token));
        let url = format!("{}?list-type=2&prefix={prefix}{token}", self.bucket_url);
        self.send(&Method::GET, &url, &[], &[])
    }

    fn parse(&self, page: &[u8]) -> Option<Page> {
        let xml = String::from_utf8_lossy(page);
        let next = xml_values(&xml, "NextContinuationToken").into_iter().next();
        Some((xml_values(&xml, "Key"), next))
    }

    /// `Content-MD5`: S3 asked for it on this call before 2025, and some
    /// S3-compatible stores still do.
    fn lifecycle(&self, rules: Option<&Value>) -> Option<Response> {
        let url = format!("{}?lifecycle", self.bucket_url);
        let Some(rules) = rules else {
            return Some(self.send(&Method::GET, &url, &[], &[]));
        };
        let xml = lifecycle_xml(rules);
        let md5 = STANDARD.encode(<md5::Md5 as md5::Digest>::digest(&xml));
        Some(self.send(&Method::PUT, &url, xml.as_bytes(), &[("content-md5", &md5)]))
    }

    /// Repro It names each of its rules `reproit-...`.
    fn foreign_rules(&self, current: &[u8], _rules: &Value) -> bool {
        let xml = String::from_utf8_lossy(current);
        let ids = xml_values(&xml, "ID");
        let ours = ids.iter().filter(|id| id.starts_with("reproit-")).count();
        xml.matches("<Rule>").count() != ours
    }
}

/// The S3 XML of the rules in the JSON form that the AWS CLI takes.
fn lifecycle_xml(rules: &Value) -> String {
    let text = |value: &Value| {
        let text: String = value.as_str().map_or_else(|| value.to_string(), Into::into);
        let text = text.replace('&', "&amp;").replace('<', "&lt;");
        text.replace('>', "&gt;")
    };
    let rule = |rule: &Value| {
        let (id, status) = (text(&rule["ID"]), text(&rule["Status"]));
        let prefix = text(&rule["Filter"]["Prefix"]);
        let days = text(&rule["Expiration"]["Days"]);
        format!(
            "<Rule><ID>{id}</ID><Filter><Prefix>{prefix}</Prefix></Filter><Status>{status}\
             </Status><Expiration><Days>{days}</Days></Expiration></Rule>"
        )
    };
    let rules = rules["Rules"].as_array().into_iter().flatten();
    let rules: String = rules.map(rule).collect();
    format!(
        "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{rules}</LifecycleConfiguration>"
    )
}

/// The AWS default chain, in the order of the AWS SDKs: environment
/// variables, the shared credentials file, web identity, the ECS container
/// endpoint, and EC2 `IMDSv2`.
fn aws_credentials(env: &Env, region: &str) -> Found {
    if let (Some(id), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return issue(id, secret, env("AWS_SESSION_TOKEN"), None);
    }
    if let Some(found) = profile(env)? {
        return Ok(found);
    }
    if let (Some(file), Some(role)) = (env("AWS_WEB_IDENTITY_TOKEN_FILE"), env("AWS_ROLE_ARN")) {
        return web_identity(env, &file, &role, region);
    }
    if let Some(full) = env("AWS_CONTAINER_CREDENTIALS_FULL_URI") {
        return ecs_credentials(env, &http_url("AWS_CONTAINER_CREDENTIALS_FULL_URI", &full)?);
    }
    if let Some(path) = env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
        let path = path.starts_with('/').then_some(path);
        let path = path.ok_or("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI is not a path")?;
        return ecs_credentials(env, &format!("http://169.254.170.2{path}"));
    }
    if env("AWS_EC2_METADATA_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return Err("no credentials in the environment, a profile, or ECS".into());
    }
    imds(env).map_err(|e| format!("no credentials found (EC2 IMDS: {e})"))
}

fn issue(id: String, secret: String, token: Option<String>, at: Option<&str>) -> Found {
    if id.is_empty() || secret.is_empty() || token.as_ref().is_some_and(String::is_empty) {
        return Err("the credentials are incomplete".into());
    }
    let expiry = at.map(|at| http::parse_utc(at).ok_or("the expiration is not a UTC time"));
    let expiry = expiry.transpose()?;
    let credentials = Credentials::new(id, secret, token, expiry, "reproit");
    Ok((credentials, expiry))
}

/// Static keys from the shared credentials file. Other profile kinds (SSO,
/// role chains) are not read.
fn profile(env: &Env) -> Result<Option<Expiring<Credentials>>, String> {
    let file = env("AWS_SHARED_CREDENTIALS_FILE").or_else(|| {
        let home = env("HOME").or_else(|| env("USERPROFILE"))?;
        Some(format!("{home}/.aws/credentials"))
    });
    let Some(file) = file.filter(|f| std::path::Path::new(f).is_file()) else {
        return Ok(None);
    };
    let text = http::read_small(&file)?;
    let wanted = env("AWS_PROFILE").unwrap_or_else(|| "default".into());
    let (mut section, mut values) = (String::new(), std::collections::HashMap::new());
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
fn web_identity(env: &Env, file: &str, role: &str, region: &str) -> Found {
    let token = encode(http::read_small(file)?.trim(), false);
    let sts = format!("https://sts.{region}.amazonaws.com");
    let sts = env_url(env, "AWS_ENDPOINT_URL_STS", &sts)?;
    let session = env("AWS_ROLE_SESSION_NAME").unwrap_or_else(|| "reproit".into());
    let (role, session) = (encode(role, false), encode(&session, false));
    let form = format!(
        "Action=AssumeRoleWithWebIdentity&Version=2011-06-15&RoleArn={role}\
         &RoleSessionName={session}&WebIdentityToken={token}"
    );
    let body = credential(http::post_form(format!("{sts}/"), form)?)?;
    let xml = String::from_utf8_lossy(&body);
    let value = |tag| xml_values(&xml, tag).into_iter().next().unwrap_or_default();
    let (id, secret) = (value("AccessKeyId"), value("SecretAccessKey"));
    let (token, at) = (value("SessionToken"), value("Expiration"));
    issue(id, secret, Some(token), Some(&at))
}

fn json_credentials(body: &[u8]) -> Found {
    let invalid = "the credential response is not valid";
    let json: serde_json::Value = serde_json::from_slice(body).map_err(|_| invalid)?;
    let text = |field: &str| json[field].as_str().map(str::to_owned).ok_or(invalid);
    let (id, secret) = (text("AccessKeyId")?, text("SecretAccessKey")?);
    issue(id, secret, Some(text("Token")?), Some(&text("Expiration")?))
}

/// ECS and EKS Pod Identity: the container credentials endpoint.
fn ecs_credentials(env: &Env, url: &str) -> Found {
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
fn imds(env: &Env) -> Found {
    let base = env_url(env, "AWS_EC2_METADATA_SERVICE_ENDPOINT", http::IMDS)?;
    let client = http::client()?;
    let token = client.put(format!("{base}/latest/api/token"));
    let token = credential(token.header("x-aws-ec2-metadata-token-ttl-seconds", "21600"))?;
    let token = String::from_utf8(token).map_err(|_| "the IMDS token is not text")?;
    let roles_url = format!("{base}/latest/meta-data/iam/security-credentials/");
    let get = |url: String| credential(client.get(url).header("x-aws-ec2-metadata-token", &token));
    let roles = String::from_utf8(get(roles_url.clone())?).unwrap_or_default();
    let role = roles.lines().next().unwrap_or_default().trim();
    let valid = |b: u8| b.is_ascii_alphanumeric() || b"+=,.@_-".contains(&b);
    if role.is_empty() || !role.bytes().all(valid) {
        return Err("the instance has no valid IAM role".into());
    }
    json_credentials(&get(format!("{roles_url}{role}"))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Store;
    use crate::sink::http::stub::{self, Stub};

    const CREDS: &str = r#"{"Code":"Success","AccessKeyId":"KEYFROMSTUB","SecretAccessKey":"s",
        "Token":"session-token","Expiration":"2099-01-01T00:00:00Z"}"#;

    fn store(stub: &Stub, env: &[(&str, &str)]) -> Store {
        let sink = Sink {
            url: "s3://bucket/prefix".into(),
            endpoint: Some(stub.url.clone()),
            region: None,
            retention_days: None,
            public_key: None,
        };
        Store::remote(&sink, sink.location().unwrap(), stub::env(env)).unwrap()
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

    /// `init` sets the rules with one signed PUT that carries `Content-MD5`,
    /// and refuses to drop a rule that it did not write.
    #[test]
    fn lifecycle_rules_are_put_as_signed_xml_unless_the_bucket_has_its_own() {
        let rules = serde_json::json!({ "Rules": [{ "ID": "reproit-captures",
            "Status": "Enabled", "Filter": { "Prefix": "prefix/captures/" },
            "Expiration": { "Days": 30 } }] });
        let env = [
            ("AWS_ACCESS_KEY_ID", "ENVKEY"),
            ("AWS_SECRET_ACCESS_KEY", "s"),
        ];
        let current = |xml: &'static str| {
            stub::serve(move |line| match line.starts_with("GET") {
                true if xml.is_empty() => (404, "<Code>NoSuchLifecycleConfiguration</Code>".into()),
                true => (200, xml.into()),
                false => (200, String::new()),
            })
        };
        let none = current("");
        assert!(store(&none, &env).set_lifecycle(&rules).unwrap());
        let put = &none.requests("put /bucket?lifecycle")[0];
        assert!(put.contains("content-md5: "), "{put}");
        assert!(
            put.contains("signedheaders=content-md5;"),
            "the MD5 is signed: {put}"
        );
        let rule = "<rule><id>reproit-captures</id><filter><prefix>prefix/captures/</prefix>\
                    </filter><status>enabled</status><expiration><days>30</days></expiration>";
        assert!(put.contains(rule), "{put}");

        let ours = current("<Rule><ID>reproit-captures</ID></Rule>");
        assert!(store(&ours, &env).set_lifecycle(&rules).unwrap());
        let theirs = current("<Rule><ID>reproit-captures</ID></Rule><Rule><ID>logs</ID></Rule>");
        let error = store(&theirs, &env)
            .set_lifecycle(&rules)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("rules that Repro It did not write"),
            "{error}"
        );
        assert_eq!(theirs.requests("put "), Vec::<String>::new());
    }

    /// Decision 242: a bucket with the rules of an older init, where the
    /// subject index expired after 365 days, gets the new rules.
    #[test]
    fn the_rules_of_an_older_init_are_replaced() {
        let rule = |dir: &str, days: u32| {
            serde_json::json!({ "ID": format!("reproit-{dir}"), "Status": "Enabled",
                "Filter": { "Prefix": format!("prefix/{dir}/") }, "Expiration": { "Days": days } })
        };
        let old = lifecycle_xml(
            &serde_json::json!({ "Rules": [rule("captures", 30), rule("subjects", 365)] }),
        );
        let new = serde_json::json!({ "Rules": [rule("captures", 30), rule("subjects", 30)] });
        let env = [
            ("AWS_ACCESS_KEY_ID", "ENVKEY"),
            ("AWS_SECRET_ACCESS_KEY", "s"),
        ];
        let bucket = stub::serve(move |line| {
            (
                200,
                if line.starts_with("GET") {
                    old.clone()
                } else {
                    String::new()
                },
            )
        });
        assert!(store(&bucket, &env).set_lifecycle(&new).unwrap());
        let put = &bucket.requests("put /bucket?lifecycle")[0];
        let subjects = "<id>reproit-subjects</id><filter><prefix>prefix/subjects/</prefix></filter>\
                        <status>enabled</status><expiration><days>30</days>";
        assert!(put.contains(subjects), "{put}");
    }
}
