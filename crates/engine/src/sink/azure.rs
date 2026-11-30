//! Azure Blob Storage through the Blob REST API.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{KeyInit, Mac};
use reproit_record::config::{Sink, SinkLocation};
use reqwest::Method;

use super::http::{
    self, Cached, Env, Expiring, OBJECT_BYTES, Response, bearer_token, credential, encode,
    http_url, object_name, relative, xml_values,
};
use super::{Page, Remote, SinkError};

const API_VERSION: &str = "2021-08-06";
const RESOURCE: &str = "https%3A%2F%2Fstorage.azure.com%2F";

#[derive(Clone)]
enum Auth {
    /// A SAS token: query parameters added to each URL.
    Sas(String),
    /// The account key, for `SharedKey` signing.
    Key(Vec<u8>),
    /// The `Authorization` value with a managed identity token.
    Bearer(String),
}

pub struct AzureStore {
    /// The account URL, for example `https://acct.blob.core.windows.net`.
    endpoint: String,
    account: String,
    container: String,
    prefix: String,
    env: Env,
    auth: Cached<Auth>,
}

impl AzureStore {
    pub(super) fn from_config(sink: &Sink, env: Env) -> Result<AzureStore, SinkError> {
        let Ok(SinkLocation::Azure {
            account,
            container,
            prefix,
        }) = sink.location()
        else {
            return Err(SinkError::Config(format!("[sink] url {:?}", sink.url)));
        };
        let endpoint = match &sink.endpoint {
            Some(url) => http_url("[sink] endpoint", url).map_err(SinkError::Config)?,
            None => format!("https://{account}.blob.core.windows.net"),
        };
        Ok(AzureStore {
            endpoint,
            account,
            container,
            prefix,
            env,
            auth: Cached::new(),
        })
    }
}

impl Remote for AzureStore {
    fn sink(&self) -> &'static str {
        "Azure"
    }

    fn object(&self, method: &Method, key: &str, body: &[u8]) -> Response {
        self.send(method, Some(key), &[], body)
    }

    fn page(&self, prefix: &str, marker: Option<&str>) -> Result<Page, SinkError> {
        let full_prefix = object_name(&self.prefix, prefix);
        let mut query = vec![("comp", "list"), ("prefix", full_prefix.as_str())];
        query.push(("restype", "container"));
        if let Some(marker) = marker {
            query.push(("marker", marker));
        }
        let result = self.send(&Method::GET, None, &query, &[]);
        let page = http::checked("Azure", "LIST", prefix, result)?;
        let xml = String::from_utf8_lossy(&page);
        let next = xml_values(&xml, "NextMarker")
            .into_iter()
            .find(|m| !m.is_empty());
        Ok((relative(&self.prefix, xml_values(&xml, "Name")), next))
    }
}

impl AzureStore {
    /// One request to the container (`key` is `None`) or to a blob. `query`
    /// is sorted by name and not encoded.
    fn send(
        &self,
        method: &Method,
        key: Option<&str>,
        query: &[(&str, &str)],
        body: &[u8],
    ) -> Response {
        let auth = self
            .auth
            .get(|| azure_auth(&self.env))
            .map_err(|e| e.to_string())?;
        let mut path = format!("/{}", self.container);
        if let Some(key) = key {
            path = format!("{path}/{}", encode(&object_name(&self.prefix, key), true));
        }
        let mut pairs: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{k}={}", encode(v, false)))
            .collect();
        if let Auth::Sas(sas) = &auth {
            pairs.push(sas.clone());
        }
        let mut url = format!("{}{path}", self.endpoint);
        if !pairs.is_empty() {
            url = format!("{url}?{}", pairs.join("&"));
        }
        let date = httpdate::fmt_http_date(std::time::SystemTime::now());
        let mut request = http::client()?
            .request(method.clone(), url)
            .header("x-ms-date", &date)
            .header("x-ms-version", API_VERSION);
        let mut content = (String::new(), "");
        if *method == Method::PUT {
            let length = if body.is_empty() {
                String::new()
            } else {
                body.len().to_string()
            };
            content = (length, "application/json");
            request = request
                .header("x-ms-blob-type", "BlockBlob")
                .header("content-type", content.1)
                .body(body.to_vec());
        }
        match &auth {
            Auth::Sas(_) => {}
            Auth::Bearer(token) => request = request.header("authorization", token),
            Auth::Key(key) => {
                let value = self.shared_key(key, method, &path, query, &date, &content)?;
                request = request.header("authorization", value);
            }
        }
        http::send(request, OBJECT_BYTES)
    }

    /// The `SharedKey` authorization. Only `x-ms-blob-type` is added on a
    /// PUT, and it sorts first among the `x-ms-` headers.
    fn shared_key(
        &self,
        key: &[u8],
        method: &Method,
        path: &str,
        query: &[(&str, &str)],
        date: &str,
        (length, content_type): &(String, &str),
    ) -> Result<String, String> {
        let blob_type = if content_type.is_empty() {
            ""
        } else {
            "x-ms-blob-type:BlockBlob\n"
        };
        // A path-style endpoint (Azurite) has the account in its path too.
        let account_path = self.endpoint.splitn(4, '/').nth(3).unwrap_or_default();
        let mut resource = format!("/{}", self.account);
        if !account_path.is_empty() {
            resource = format!("{resource}/{account_path}");
        }
        resource.push_str(path);
        resource.extend(
            query
                .iter()
                .map(|(name, value)| format!("\n{name}:{value}")),
        );
        let to_sign = format!(
            "{method}\n\n\n{length}\n\n{content_type}\n\n\n\n\n\n\n{blob_type}\
             x-ms-date:{date}\nx-ms-version:{API_VERSION}\n{resource}"
        );
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key)
            .map_err(|_| "the account key is not valid".to_owned())?;
        mac.update(to_sign.as_bytes());
        let signature = STANDARD.encode(mac.finalize().into_bytes());
        Ok(format!("SharedKey {}:{signature}", self.account))
    }
}

/// A SAS token or an account key from the environment, or else a managed
/// identity token.
fn azure_auth(env: &Env) -> Result<Expiring<Auth>, SinkError> {
    let fail = |reason: String| SinkError::Credentials(format!("Azure: {reason}"));
    if let Some(sas) = env("AZURE_STORAGE_SAS_TOKEN") {
        let sas = sas.trim_start_matches('?').to_owned();
        let valid = |b: u8| b.is_ascii_alphanumeric() || b"%&=-_.~:+/".contains(&b);
        if sas.is_empty() || !sas.bytes().all(valid) {
            return Err(fail("AZURE_STORAGE_SAS_TOKEN is not a query string".into()));
        }
        return Ok((Auth::Sas(sas), None));
    }
    if let Some(key) = env("AZURE_STORAGE_KEY") {
        let key = STANDARD
            .decode(key.trim())
            .map_err(|_| fail("AZURE_STORAGE_KEY is not base64".into()))?;
        return Ok((Auth::Key(key), None));
    }
    let client = http::client().map_err(fail)?;
    let client_id = env("AZURE_CLIENT_ID")
        .map(|id| format!("&client_id={}", encode(&id, false)))
        .unwrap_or_default();
    let request = if let (Some(endpoint), Some(header)) =
        (env("IDENTITY_ENDPOINT"), env("IDENTITY_HEADER"))
    {
        // Container Apps and App Service.
        let endpoint = http_url("IDENTITY_ENDPOINT", &endpoint).map_err(fail)?;
        let url = format!("{endpoint}?api-version=2019-08-01&resource={RESOURCE}{client_id}");
        client.get(url).header("x-identity-header", header)
    } else {
        let host = env("AZURE_POD_IDENTITY_AUTHORITY_HOST")
            .unwrap_or_else(|| "http://169.254.169.254".into());
        let host = http_url("AZURE_POD_IDENTITY_AUTHORITY_HOST", &host).map_err(fail)?;
        let url = format!(
            "{host}/metadata/identity/oauth2/token?api-version=2018-02-01&resource={RESOURCE}\
             {client_id}"
        );
        client.get(url).header("metadata", "true")
    };
    let body = credential(request).map_err(|e| fail(format!("managed identity: {e}")))?;
    let (token, expiry) = bearer_token(&body).map_err(fail)?;
    Ok((Auth::Bearer(token), expiry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::Store;
    use crate::sink::http::stub::{self, Stub};
    use reproit_record::config::SinkKind;

    const TOKEN: &str = r#"{"access_token":"mi-token","expires_on":"4102444800"}"#;

    fn store(stub: &Stub, env: &[(&str, &str)]) -> Store {
        let sink = Sink {
            kind: SinkKind::Azure,
            url: "azure://acct/caps/prefix".into(),
            endpoint: Some(stub.url.clone()),
            region: None,
        };
        Store::Azure(AzureStore::from_config(&sink, stub::env(env)).unwrap())
    }

    fn answer(line: &str) -> (u16, String) {
        (200, if line.contains("/token") { TOKEN } else { "" }.into())
    }

    #[test]
    fn imds_managed_identity_token_is_sent() {
        let stub = stub::serve(answer);
        let env = [("AZURE_POD_IDENTITY_AUTHORITY_HOST", stub.url.as_str())];
        store(&stub, &env).put("captures/a.json", b"{}").unwrap();
        let token = &stub.requests("get /metadata/identity/oauth2/token?")[0];
        assert!(token.contains("resource=https%3a%2f%2fstorage.azure.com%2f"));
        assert!(token.contains("metadata: true"));
        let put = &stub.requests("put /caps/prefix/captures/a.json")[0];
        assert!(put.contains("authorization: bearer mi-token"));
        assert!(put.contains("x-ms-blob-type: blockblob"));
    }

    #[test]
    fn container_apps_identity_and_sas_are_used() {
        let stub = stub::serve(answer);
        let endpoint = format!("{}/token", stub.url);
        let env = [
            ("IDENTITY_ENDPOINT", endpoint.as_str()),
            ("IDENTITY_HEADER", "ident-secret"),
        ];
        store(&stub, &env).get("captures/a.json").unwrap();
        assert!(
            stub.requests("get /token?api-version=2019-08-01")[0]
                .contains("x-identity-header: ident-secret")
        );
        assert!(stub.requests("get /caps/")[0].contains("authorization: bearer mi-token"));

        let stub = stub::serve(answer);
        let env = [("AZURE_STORAGE_SAS_TOKEN", "?sv=2021&sig=abc%3D")];
        store(&stub, &env).list("captures/").unwrap();
        let list = &stub.requests("get /caps?")[0];
        assert!(list.starts_with(
            "get /caps?comp=list&prefix=prefix%2fcaptures%2f&restype=container&sv=2021&sig=abc%3d "
        ));
        let bad = store(&stub, &[("AZURE_STORAGE_SAS_TOKEN", "a b")])
            .get("k")
            .unwrap_err();
        assert!(bad.to_string().contains("not a query string"));
    }
}
