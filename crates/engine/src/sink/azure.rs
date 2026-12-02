//! Azure Blob Storage through the Blob REST API.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{KeyInit, Mac};
use reproit_record::config::Sink;
use reqwest::Method;

use super::http::{self, Cached, Env, Fetched, Response, encode, env_url, http_url, xml_values};
use super::{Opened, Page, Remote};

const API_VERSION: &str = "2021-08-06";
const RESOURCE: &str = "https%3A%2F%2Fstorage.azure.com%2F";

/// Query parameters, sorted by name and not encoded.
type Query<'a> = &'a [(&'a str, &'a str)];

/// Sorted by name, as `SharedKey` signing needs: a `marker` after `restype`
/// made every second page fail with key auth.
fn list_query<'a>(prefix: &'a str, marker: Option<&'a str>) -> Vec<(&'a str, &'a str)> {
    let marker = marker.map(|marker| ("marker", marker));
    let rest = [("prefix", prefix), ("restype", "container")];
    std::iter::once(("comp", "list"))
        .chain(marker)
        .chain(rest)
        .collect()
}

#[derive(Clone)]
enum Auth {
    /// A SAS token: query parameters added to each URL.
    Sas(String),
    Key(Vec<u8>),
    /// The `Authorization` value with a managed identity token.
    Bearer(String),
}

struct AzureStore {
    /// The account URL, for example `https://acct.blob.core.windows.net`.
    endpoint: String,
    account: String,
    container: String,
    auth: Cached<Auth>,
}

pub(super) fn open(sink: &Sink, account: String, container: String, env: Env) -> Opened {
    let default = format!("https://{account}.blob.core.windows.net");
    let (endpoint, origin) = http::endpoint(sink, &env, &[], &default)?;
    let target = (format!("{endpoint}/{container}"), origin);
    let auth = Cached::new("Azure", env);
    Ok((
        Box::new(AzureStore {
            endpoint,
            account,
            container,
            auth,
        }),
        target,
    ))
}

impl AzureStore {
    /// One request to the container (`name` is `None`) or to a blob.
    fn send(&self, verb: &Method, name: Option<&str>, query: Query, body: &[u8]) -> Response {
        let auth = self.auth.get(azure_auth)?;
        let blob = name.map(|name| format!("/{}", encode(name, true)));
        let path = format!("/{}{}", self.container, blob.unwrap_or_default());
        let encoded = |(name, value): &(&str, &str)| format!("{name}={}", encode(value, false));
        let mut pairs: Vec<String> = query.iter().map(encoded).collect();
        if let Auth::Sas(sas) = &auth {
            pairs.push(sas.clone());
        }
        // A blob name is encoded, so only an empty query leaves a `?` at the end.
        let url = format!("{}{path}?{}", self.endpoint, pairs.join("&"));
        let date = httpdate::fmt_http_date(std::time::SystemTime::now());
        let request = http::client()?.request(verb.clone(), url.trim_end_matches('?'));
        let request = request.header("x-ms-date", &date);
        let mut request = request.header("x-ms-version", API_VERSION);
        let put_length = (*verb == Method::PUT).then_some(body.len());
        if put_length.is_some() {
            let blob = request.header("x-ms-blob-type", "BlockBlob");
            let typed = blob.header("content-type", "application/json");
            request = typed.body(body.to_vec());
        }
        let authorization = match &auth {
            Auth::Sas(_) => return http::send(request, http::OBJECT_BYTES),
            Auth::Bearer(token) => token.clone(),
            // The `SharedKey` authorization. Only `x-ms-blob-type` is added
            // on a PUT, and it sorts first among the `x-ms-` headers.
            Auth::Key(key) => {
                let (content_type, blob_type) = match put_length {
                    None => ("", ""),
                    Some(_) => ("application/json", "x-ms-blob-type:BlockBlob\n"),
                };
                // A zero length is signed as an empty string.
                let length = put_length.filter(|n| *n > 0).map(|n| n.to_string());
                let length = length.unwrap_or_default();
                // A path-style endpoint (Azurite) has the account in its path too.
                let account_path = self.endpoint.splitn(4, '/').nth(3).unwrap_or_default();
                let slash = if account_path.is_empty() { "" } else { "/" };
                let mut resource = format!("/{}{slash}{account_path}{path}", self.account);
                let pair = |(name, value): &(&str, &str)| format!("\n{name}:{value}");
                resource.extend(query.iter().map(pair));
                let to_sign = format!(
                    "{verb}\n\n\n{length}\n\n{content_type}\n\n\n\n\n\n\n{blob_type}\
                     x-ms-date:{date}\nx-ms-version:{API_VERSION}\n{resource}"
                );
                let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key)
                    .map_err(|_| "the account key is not valid".to_owned())?;
                mac.update(to_sign.as_bytes());
                let signature = STANDARD.encode(mac.finalize().into_bytes());
                format!("SharedKey {}:{signature}", self.account)
            }
        };
        let request = request.header("authorization", authorization);
        http::send(request, http::OBJECT_BYTES)
    }
}

impl Remote for AzureStore {
    fn object(&self, method: &Method, name: &str, body: &[u8]) -> Response {
        self.send(method, Some(name), &[], body)
    }

    fn list(&self, prefix: &str, marker: Option<&str>) -> Response {
        self.send(&Method::GET, None, &list_query(prefix, marker), &[])
    }

    fn parse(&self, page: &[u8]) -> Option<Page> {
        let xml = String::from_utf8_lossy(page);
        let markers = xml_values(&xml, "NextMarker");
        let next = markers.into_iter().find(|m| !m.is_empty());
        Some((xml_values(&xml, "Name"), next))
    }
}

/// A SAS token or an account key from the environment, or else a managed
/// identity token.
fn azure_auth(env: &Env) -> Fetched<Auth> {
    if let Some(sas) = env("AZURE_STORAGE_SAS_TOKEN") {
        let sas = sas.trim_start_matches('?').to_owned();
        let valid = |b: u8| b.is_ascii_alphanumeric() || b"%&=-_.~:+/".contains(&b);
        if sas.is_empty() || !sas.bytes().all(valid) {
            return Err("AZURE_STORAGE_SAS_TOKEN is not a query string".into());
        }
        return Ok((Auth::Sas(sas), None));
    }
    if let Some(key) = env("AZURE_STORAGE_KEY") {
        let key = STANDARD.decode(key.trim());
        let key = key.map_err(|_| "AZURE_STORAGE_KEY is not base64")?;
        return Ok((Auth::Key(key), None));
    }
    let client_id = http::param("client_id", env("AZURE_CLIENT_ID").as_deref());
    let query = format!("resource={RESOURCE}{client_id}");
    let request = if let (Some(endpoint), Some(header)) =
        (env("IDENTITY_ENDPOINT"), env("IDENTITY_HEADER"))
    {
        // Container Apps and App Service.
        let endpoint = http_url("IDENTITY_ENDPOINT", &endpoint)?;
        let url = format!("{endpoint}?api-version=2019-08-01&{query}");
        http::client()?.get(url).header("x-identity-header", header)
    } else {
        let host = env_url(env, "AZURE_POD_IDENTITY_AUTHORITY_HOST", http::IMDS)?;
        let url = format!("{host}/metadata/identity/oauth2/token?api-version=2018-02-01&{query}");
        http::client()?.get(url).header("metadata", "true")
    };
    let (token, expiry) = http::bearer(request, "managed identity")?;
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
            retention_days: None,
            public_key: None,
        };
        Store::remote(&sink, sink.location().unwrap(), stub::env(env)).unwrap()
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
        let next = list_query("p", Some("m"));
        assert!(
            next.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "{next:?}"
        );
        let bad = store(&stub, &[("AZURE_STORAGE_SAS_TOKEN", "a b")])
            .get("k")
            .unwrap_err();
        assert!(bad.to_string().contains("not a query string"));
    }
}
