//! Compressed bodies of an export. The file holds each one decoded, so that its values can be made
//! synthetic, with headers that match.

use anyhow::{Context, Result, bail};
use reproit_engine::{Decoded, Redactor, unpack};
use reproit_record::{Body, Call, Capture, Effect, Limits, Reply};

/// `capture` with the decoded text of each compressed body that replay gives the app or compares
/// with its answer. A request body of a call stays as it is, because replay compares its bytes.
///
/// # Errors
/// A body cannot be decoded, or is over the limit of a capture once decoded.
pub fn unpacked(capture: &Capture) -> Result<Capture> {
    let mut out = capture.clone();
    let request = &mut out.request;
    message(&mut request.headers, &mut request.body).context("cannot export the request")?;
    if let Some(response) = &mut out.outcome.response {
        message(&mut response.headers, &mut response.body).context("cannot export the response")?;
    }
    for (list, phase) in
        [(&mut out.support, "setup"), (&mut out.boot, "startup"), (&mut out.effects, "request")]
    {
        for (at, Effect { call, reply, .. }) in list.iter_mut().enumerate() {
            if let Reply::Http { headers, body, .. } = reply {
                message(headers, body).with_context(|| {
                    let of = named(call);
                    format!("cannot export the reply of {phase} call {}{of}", at + 1)
                })?;
            }
        }
    }
    Ok(out)
}

/// ` (GET https://host/path)`, without the query, which can hold a secret.
fn named(call: &Call) -> String {
    let Call::Http { method, url, .. } = call else { return String::new() };
    let mut url = url.split(['?', '#']).next().unwrap_or_default().to_owned();
    Redactor::new(&[], &[]).text(&mut url);
    format!(" ({method} {url})")
}

fn message(headers: &mut Vec<(String, String)>, body: &mut Body) -> Result<()> {
    let limit = Limits::DEFAULT.max_body_bytes;
    let text = match unpack(headers, body) {
        Decoded::Plain => return Ok(()),
        Decoded::Bytes(bytes) if bytes.len() <= limit => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => bail!("the decompressed body is binary, so it cannot be made safe"),
        },
        Decoded::Bytes(_) | Decoded::Unreadable => bail!(
            "the compressed body cannot be read: its encoding is unknown, its bytes are broken, \
             or it decompresses to more than {limit} bytes (4 MiB), which is the most that export \
             reads. No option of export changes this"
        ),
    };
    let is = |name: &str, wanted: &str| name.eq_ignore_ascii_case(wanted);
    headers.retain(|(name, _)| !is(name, "content-encoding") && !is(name, "transfer-encoding"));
    *body = Body::Text(text);
    Ok(())
}

/// Makes `content-length` say the length of the synthetic body.
pub fn fit_length(headers: &mut [(String, String)], body: &Body) {
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-length") {
            *value = body.len().to_string();
        }
    }
}
