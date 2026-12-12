//! Google Cloud Storage through the JSON API, with Application Default Credentials.

use std::time::{Duration, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reproit_record::config::Sink;
use reqwest::Method;
use reqwest::blocking::RequestBuilder;
use serde_json::Value;

use super::http::{self, Cached, Env, Fetched, Response, encode, http_url, param};
use super::{Opened, Page, Remote};

const SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";

struct GcsStore {
    endpoint: String,
    bucket: String,
    /// `None` with `STORAGE_EMULATOR_HOST`: the emulator needs no token, as in Google's libraries.
    token: Option<Cached<String>>,
}

pub(super) fn open(sink: &Sink, bucket: String, env: Env) -> Opened {
    let scheme = |host: &str| if host.contains("://") { "" } else { "http://" };
    let emulator = env("STORAGE_EMULATOR_HOST").map(|host| format!("{}{host}", scheme(&host)));
    let default = (emulator.as_deref()).unwrap_or("https://storage.googleapis.com");
    let (endpoint, origin) = http::endpoint(sink, &env, &[], default)?;
    let token = emulator.is_none().then(|| Cached::new("GCP", env));
    let target = (format!("{endpoint}/{bucket}"), origin);
    let store = GcsStore {
        endpoint,
        bucket,
        token,
    };
    Ok((Box::new(store), target))
}

impl GcsStore {
    fn send(&self, method: Method, url: &str, body: &[u8]) -> Response {
        let mut request = http::client()?.request(method, url);
        if !body.is_empty() {
            request = request.header("content-type", "application/json");
            request = request.body(body.to_vec());
        }
        if let Some(token) = &self.token {
            request = request.header("authorization", token.get(gcp_token)?);
        }
        http::send(request, http::OBJECT_BYTES)
    }
}

impl Remote for GcsStore {
    fn object(&self, method: &Method, name: &str, body: &[u8]) -> Response {
        let (endpoint, bucket, name) = (&self.endpoint, &self.bucket, encode(name, false));
        let object = format!("{endpoint}/storage/v1/b/{bucket}/o/{name}");
        let upload = format!("{endpoint}/upload/storage/v1/b/{bucket}/o?uploadType=media");
        match *method {
            Method::PUT => self.send(Method::POST, &format!("{upload}&name={name}"), body),
            Method::GET => self.send(Method::GET, &format!("{object}?alt=media"), body),
            _ => self.send(method.clone(), &object, body),
        }
    }

    fn list(&self, prefix: &str, token: Option<&str>) -> Response {
        let (endpoint, bucket, prefix) = (&self.endpoint, &self.bucket, encode(prefix, false));
        let token = param("pageToken", token);
        let url = format!("{endpoint}/storage/v1/b/{bucket}/o?prefix={prefix}{token}");
        self.send(Method::GET, &url, &[])
    }

    fn parse(&self, page: &[u8]) -> Option<Page> {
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
        let listing: Listing = serde_json::from_slice(page).ok()?;
        let names = listing.items.into_iter().map(|item| item.name).collect();
        Some((names, listing.next_page_token))
    }

    fn lifecycle(&self, rules: Option<&Value>) -> Option<Response> {
        let (endpoint, bucket) = (&self.endpoint, &self.bucket);
        let url = format!("{endpoint}/storage/v1/b/{bucket}?fields=lifecycle");
        Some(match rules {
            None => self.send(Method::GET, &url, &[]),
            Some(rules) => {
                let body = serde_json::json!({ "lifecycle": rules }).to_string();
                self.send(Method::PATCH, &url, body.as_bytes())
            }
        })
    }

    /// A GCS rule has no name, so a rule is ours when it matches the same
    /// prefixes as one of `rules`. A body that does not parse is foreign.
    fn foreign_rules(&self, current: &[u8], rules: &Value) -> bool {
        let current = serde_json::from_slice::<Value>(current).ok();
        let prefixes = |rules: &Value| -> Vec<Value> {
            let rules = rules["rule"].as_array().into_iter().flatten();
            (rules.map(|rule| rule["condition"]["matchesPrefix"].clone())).collect()
        };
        let (ours, theirs) = (prefixes(rules), current.map(|c| prefixes(&c["lifecycle"])));
        theirs.is_none_or(|theirs| theirs.iter().any(|prefix| !ours.contains(prefix)))
    }
}

/// Application Default Credentials: a key file, or the metadata server of GCE, GKE, or Cloud Run.
fn gcp_token(env: &Env) -> Fetched<String> {
    if let Some(path) = env("GOOGLE_APPLICATION_CREDENTIALS") {
        return http::bearer(service_account(&path)?, "token endpoint");
    }
    let host = env("GCE_METADATA_HOST").unwrap_or_else(|| "metadata.google.internal".into());
    let host_byte = |b: u8| b.is_ascii_alphanumeric() || b".-:[]".contains(&b);
    if !host.bytes().all(host_byte) {
        return Err("GCE_METADATA_HOST is not a host name".into());
    }
    let url = format!("http://{host}/computeMetadata/v1/instance/service-accounts/default/token");
    let request = http::client()?.get(url).header("metadata-flavor", "Google");
    http::bearer(request, "metadata server")
}

/// The token request: an RS256 JWT signed with the key file.
fn service_account(path: &str) -> Result<RequestBuilder, String> {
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
    let now = UNIX_EPOCH.elapsed().unwrap_or(Duration::ZERO).as_secs();
    let claims = serde_json::json!({
        "iss": key.client_email, "scope": SCOPE, "aud": token_uri,
        "iat": now, "exp": now + 3_600,
    });
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let unsigned = format!("{header}.{}", URL_SAFE_NO_PAD.encode(claims.to_string()));
    let signature = URL_SAFE_NO_PAD.encode(rs256(&key.private_key, unsigned.as_bytes())?);
    let grant = "urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer";
    let form = format!("grant_type={grant}&assertion={unsigned}.{signature}");
    http::post_form(token_uri, form)
}

fn rs256(pem: &str, message: &[u8]) -> Result<Vec<u8>, String> {
    use aws_lc_rs::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    let base64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let invalid = || "the private_key is not a PKCS #8 RSA key".to_owned();
    let der = STANDARD.decode(base64.trim()).map_err(|_| invalid())?;
    let pair = RsaKeyPair::from_pkcs8(&der).map_err(|_| invalid())?;
    let mut signature = vec![0; pair.public_modulus_len()];
    let random = aws_lc_rs::rand::SystemRandom::new();
    (pair.sign(&RSA_PKCS1_SHA256, &random, message, &mut signature))
        .map_err(|_| "cannot sign the token request".to_owned())?;
    Ok(signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Store;
    use crate::sink::http::stub::{self, Stub};
    use aws_lc_rs::signature::{
        KeyPair, RSA_PKCS1_2048_8192_SHA256, RsaKeyPair, UnparsedPublicKey,
    };
    use rsa::pkcs8::EncodePrivateKey as _;

    fn store(stub: &Stub, env: &[(&str, &str)]) -> Store {
        let sink = Sink {
            url: "gs://bucket/prefix".into(),
            endpoint: Some(stub.url.clone()),
            region: None,
            retention_days: None,
            public_key: None,
        };
        Store::remote(&sink, sink.location().unwrap(), stub::env(env)).unwrap()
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

    /// aws-lc takes its entropy from the system (`.cargo/config.toml`). Its
    /// CPU Jitter self-test failed at the first random bytes of 20 of 10,000
    /// processes on a Windows VM, and aws-lc then aborts (decision 350). The
    /// check reads the chosen source and does not start it.
    #[test]
    fn aws_lc_takes_its_entropy_from_the_system() {
        let jitter = aws_lc_rs::try_fips_cpu_jitter_entropy();
        assert!(
            jitter.is_err(),
            "aws-lc uses CPU Jitter entropy: build it with \
            AWS_LC_SYS_NO_JITTER_ENTROPY=1"
        );
    }

    #[test]
    fn service_account_key_signs_a_jwt() {
        // Made with the pure Rust `rsa` crate, as in decision 80. The abort
        // seen then was aws-lc's CPU Jitter self-test (decision 350).
        let key = rsa::RsaPrivateKey::new(&mut rand_core::OsRng, 2048).unwrap();
        let der = key.to_pkcs8_der().unwrap();
        let pair = RsaKeyPair::from_pkcs8(der.as_bytes()).unwrap();
        let pem = format!(
            "-----BEGIN TEST RSA KEY-----\n{}\n-----END TEST RSA KEY-----\n",
            STANDARD.encode(der.as_bytes())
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

    /// `init` sets the rules with one PATCH of the bucket `lifecycle`, and
    /// refuses to drop a rule that it did not write.
    #[test]
    fn lifecycle_rules_are_patched_unless_the_bucket_has_its_own() {
        let rules = serde_json::json!({ "rule": [{ "action": { "type": "Delete" },
            "condition": { "age": 30, "matchesPrefix": ["prefix/captures/"] } }] });
        let current = |body: &'static str| {
            stub::serve(move |line| (200, if line.starts_with("GET") { body } else { "" }.into()))
        };
        let emulator = |stub: &Stub| store(stub, &[("STORAGE_EMULATOR_HOST", &stub.url)]);
        let none = current("{}");
        assert!(emulator(&none).set_lifecycle(&rules).unwrap());
        let patch = &none.requests("patch /storage/v1/b/bucket?fields=lifecycle")[0];
        let body = serde_json::json!({ "lifecycle": rules })
            .to_string()
            .to_lowercase();
        assert!(patch.ends_with(&body), "{patch}");

        let ours =
            r#"{"lifecycle":{"rule":[{"condition":{"matchesPrefix":["prefix/captures/"]}}]}}"#;
        assert!(emulator(&current(ours)).set_lifecycle(&rules).unwrap());
        // Decision 242: the rules of an older init, with the subject index
        // at 365 days, are ours, so the new rules replace them.
        let subjects = |age| {
            serde_json::json!({ "action": { "type": "Delete" },
                "condition": { "age": age, "matchesPrefix": ["prefix/subjects/"] } })
        };
        let mut new = rules.clone();
        new["rule"].as_array_mut().unwrap().push(subjects(30));
        let mut old = new.clone();
        old["rule"][1] = subjects(365);
        let old = serde_json::json!({ "lifecycle": old }).to_string();
        let older = stub::serve(move |line| {
            (
                200,
                if line.starts_with("GET") {
                    old.clone()
                } else {
                    String::new()
                },
            )
        });
        assert!(emulator(&older).set_lifecycle(&new).unwrap());
        let patch = &older.requests("patch ")[0];
        assert!(
            patch.contains(r#""age":30,"matchesprefix":["prefix/subjects/"]"#),
            "{patch}"
        );
        let theirs = r#"{"lifecycle":{"rule":[{"condition":{"age":9}}]}}"#;
        let theirs = current(theirs);
        let error = emulator(&theirs)
            .set_lifecycle(&rules)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("rules that Repro It did not write"),
            "{error}"
        );
        assert_eq!(theirs.requests("patch "), Vec::<String>::new());
    }
}
