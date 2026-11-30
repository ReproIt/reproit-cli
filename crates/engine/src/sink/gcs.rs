//! Google Cloud Storage through the JSON API, with Application Default
//! Credentials.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reproit_record::config::{Sink, SinkLocation};
use reqwest::Method;

use super::http::{
    self, Cached, Env, Expiring, OBJECT_BYTES, Response, bearer_token, credential, encode,
    http_url, object_name, relative,
};
use super::{Page, Remote, SinkError};

const SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";

pub struct GcsStore {
    endpoint: String,
    bucket: String,
    prefix: String,
    /// `STORAGE_EMULATOR_HOST` is set: the emulator needs no token, as with
    /// the Google client libraries.
    emulator: bool,
    env: Env,
    token: Cached<String>,
}

impl GcsStore {
    pub(super) fn from_config(sink: &Sink, env: Env) -> Result<GcsStore, SinkError> {
        let Ok(SinkLocation::Gcs { bucket, prefix }) = sink.location() else {
            return Err(SinkError::Config(format!("[sink] url {:?}", sink.url)));
        };
        let emulator = env("STORAGE_EMULATOR_HOST").map(|host| {
            if host.contains("://") {
                host
            } else {
                format!("http://{host}")
            }
        });
        let endpoint = sink.endpoint.clone().or_else(|| emulator.clone());
        let endpoint = match endpoint {
            Some(url) => http_url("[sink] endpoint", &url).map_err(SinkError::Config)?,
            None => "https://storage.googleapis.com".into(),
        };
        Ok(GcsStore {
            endpoint,
            bucket,
            prefix,
            emulator: emulator.is_some(),
            env,
            token: Cached::new(),
        })
    }
}

impl Remote for GcsStore {
    fn sink(&self) -> &'static str {
        "GCS"
    }

    fn object(&self, method: &Method, key: &str, body: &[u8]) -> Response {
        let name = encode(&object_name(&self.prefix, key), false);
        let (endpoint, bucket) = (&self.endpoint, &self.bucket);
        if *method == Method::PUT {
            let url =
                format!("{endpoint}/upload/storage/v1/b/{bucket}/o?uploadType=media&name={name}");
            return self.send(Method::POST, &url, body);
        }
        let mut url = format!("{endpoint}/storage/v1/b/{bucket}/o/{name}");
        if *method == Method::GET {
            url.push_str("?alt=media");
        }
        self.send(method.clone(), &url, body)
    }

    fn page(&self, prefix: &str, token: Option<&str>) -> Result<Page, SinkError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Listing {
            #[serde(default)]
            items: Vec<Item>,
            next_page_token: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Item {
            name: String,
        }
        let full_prefix = encode(&object_name(&self.prefix, prefix), false);
        let mut url = format!(
            "{}/storage/v1/b/{}/o?prefix={full_prefix}",
            self.endpoint, self.bucket
        );
        if let Some(token) = token {
            url = format!("{url}&pageToken={}", encode(token, false));
        }
        let result = self.send(Method::GET, &url, &[]);
        let page = http::checked("GCS", "LIST", prefix, result)?;
        let listing: Listing = serde_json::from_slice(&page).map_err(|_| SinkError::Request {
            sink: "GCS",
            method: "LIST".into(),
            key: prefix.to_owned(),
            reason: "the list response is not valid".into(),
        })?;
        let names = listing.items.into_iter().map(|item| item.name).collect();
        Ok((relative(&self.prefix, names), listing.next_page_token))
    }
}

impl GcsStore {
    fn send(&self, method: Method, url: &str, body: &[u8]) -> Response {
        let mut request = http::client()?.request(method, url);
        if !body.is_empty() {
            request = request
                .header("content-type", "application/json")
                .body(body.to_vec());
        }
        if !self.emulator {
            let token = self
                .token
                .get(|| gcp_token(&self.env))
                .map_err(|e| e.to_string())?;
            request = request.header("authorization", token);
        }
        http::send(request, OBJECT_BYTES)
    }
}

/// Application Default Credentials: a service account key file, or the
/// metadata server of GCE, GKE, and Cloud Run.
fn gcp_token(env: &Env) -> Result<Expiring<String>, SinkError> {
    let fail = |reason: String| SinkError::Credentials(format!("GCP: {reason}"));
    let body = if let Some(path) = env("GOOGLE_APPLICATION_CREDENTIALS") {
        service_account(&path).map_err(fail)?
    } else {
        let host = env("GCE_METADATA_HOST").unwrap_or_else(|| "metadata.google.internal".into());
        if !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        {
            return Err(fail("GCE_METADATA_HOST is not a host name".into()));
        }
        let url =
            format!("http://{host}/computeMetadata/v1/instance/service-accounts/default/token");
        let client = http::client().map_err(fail)?;
        credential(client.get(url).header("metadata-flavor", "Google"))
            .map_err(|e| fail(format!("metadata server: {e}")))?
    };
    bearer_token(&body).map_err(fail)
}

/// Signs an RS256 JWT with the key file and trades it for a token.
fn service_account(path: &str) -> Result<Vec<u8>, String> {
    #[derive(serde::Deserialize)]
    struct KeyFile {
        r#type: String,
        client_email: String,
        private_key: String,
        token_uri: String,
    }
    let key: KeyFile = serde_json::from_str(&http::read_small(path)?)
        .map_err(|_| format!("{path} is not a service account key file"))?;
    if key.r#type != "service_account" {
        return Err(format!("{path}: type {:?} is not supported", key.r#type));
    }
    let token_uri = http_url("token_uri", &key.token_uri)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let claims = serde_json::json!({
        "iss": key.client_email, "scope": SCOPE, "aud": token_uri,
        "iat": now, "exp": now + 3_600,
    });
    let unsigned = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = rs256(&key.private_key, unsigned.as_bytes())?;
    let form = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={unsigned}.{}",
        URL_SAFE_NO_PAD.encode(signature)
    );
    let request = http::client()?
        .post(token_uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form);
    credential(request).map_err(|e| format!("token endpoint: {e}"))
}

fn rs256(pem: &str, message: &[u8]) -> Result<Vec<u8>, String> {
    use aws_lc_rs::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    let base64: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let invalid = || "the private_key is not a PKCS #8 RSA key".to_owned();
    let der = STANDARD.decode(base64.trim()).map_err(|_| invalid())?;
    let pair = RsaKeyPair::from_pkcs8(&der).map_err(|_| invalid())?;
    let mut signature = vec![0; pair.public_modulus_len()];
    let random = aws_lc_rs::rand::SystemRandom::new();
    pair.sign(&RSA_PKCS1_SHA256, &random, message, &mut signature)
        .map_err(|_| "cannot sign the token request".to_owned())?;
    Ok(signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Store;
    use crate::sink::http::stub::{self, Stub};
    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::rsa::KeySize;
    use aws_lc_rs::signature::{
        KeyPair, RSA_PKCS1_2048_8192_SHA256, RsaKeyPair, UnparsedPublicKey,
    };
    use reproit_record::config::SinkKind;

    fn store(stub: &Stub, env: &[(&str, &str)]) -> Store {
        let sink = Sink {
            kind: SinkKind::Gcs,
            url: "gs://bucket/prefix".into(),
            endpoint: Some(stub.url.clone()),
            region: None,
        };
        Store::Gcs(GcsStore::from_config(&sink, stub::env(env)).unwrap())
    }

    #[test]
    fn metadata_server_token_is_sent() {
        let stub = stub::serve(|line| {
            let token = r#"{"access_token":"meta-token","expires_in":3599,"token_type":"Bearer"}"#;
            (
                200,
                if line.contains("computeMetadata") {
                    token
                } else {
                    ""
                }
                .into(),
            )
        });
        let host = stub.url.trim_start_matches("http://").to_owned();
        let gcs = store(&stub, &[("GCE_METADATA_HOST", &host)]);
        gcs.put("captures/a.json", b"{}").unwrap();
        gcs.put("captures/b.json", b"{}").unwrap();
        let metadata = stub.requests("get /computemetadata/");
        assert_eq!(metadata.len(), 1, "the token is cached");
        assert!(metadata[0].contains("metadata-flavor: google"));
        let uploads = stub.requests("post /upload/storage/v1/b/bucket/o?uploadtype=media");
        assert_eq!(uploads.len(), 2);
        assert!(uploads[0].contains("name=prefix%2fcaptures%2fa.json"));
        assert!(uploads[0].contains("authorization: bearer meta-token"));
    }

    #[test]
    fn service_account_key_signs_a_jwt() {
        let pair = RsaKeyPair::generate(KeySize::Rsa2048).unwrap();
        let pem = format!(
            "-----BEGIN TEST RSA KEY-----\n{}\n-----END TEST RSA KEY-----\n",
            STANDARD.encode(pair.as_der().unwrap().as_ref())
        );
        let stub = stub::serve(|line| {
            let token = r#"{"access_token":"sa-token","expires_in":3599}"#;
            (
                200,
                if line.starts_with("POST /token") {
                    token
                } else {
                    ""
                }
                .into(),
            )
        });
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("key.json");
        let key = serde_json::json!({"type": "service_account", "client_email": "a@b.iam",
            "private_key": pem, "token_uri": format!("{}/token", stub.url)});
        std::fs::write(&key_file, key.to_string()).unwrap();
        let env = [("GOOGLE_APPLICATION_CREDENTIALS", key_file.to_str().unwrap())];
        store(&stub, &env).put("captures/a.json", b"{}").unwrap();
        let upload = &stub.requests("post /upload/")[0];
        assert!(upload.contains("authorization: bearer sa-token"));

        let heads = stub.heads.lock().unwrap();
        let form = heads[0].rsplit("\r\n").next().unwrap();
        assert!(
            form.starts_with("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer")
        );
        let jwt = form.split("assertion=").nth(1).unwrap();
        let (unsigned, signature) = jwt.rsplit_once('.').unwrap();
        let claims = URL_SAFE_NO_PAD
            .decode(unsigned.split('.').nth(1).unwrap())
            .unwrap();
        let claims: serde_json::Value = serde_json::from_slice(&claims).unwrap();
        assert_eq!(claims["iss"], "a@b.iam");
        assert_eq!(claims["scope"], SCOPE);
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pair.public_key().as_ref())
            .verify(
                unsigned.as_bytes(),
                &URL_SAFE_NO_PAD.decode(signature).unwrap(),
            )
            .unwrap();
    }
}
