//! One capture with synthetic values. The first pass reads every value, and the second one writes.
//! A part that this module cannot read stops the export.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use reproit_engine::{Known, Redactor};
use reproit_proxy::is_session_sql;
use reproit_record::{
    Body, Call, Capture, Effect, ErrorIdentity, HttpRequest, OpId, PgStep, Reply,
};
use serde_json::Value;

use super::catalog::is_catalog;
use super::notes::{Notes, PrivateLeft};
use super::pg::{Source, plain_text};
use super::scrubber::{Keep, PRIVATE, Scrubber, is_digits};
use super::unpack::{fit_length, unpacked};
use super::{mysql, pg, redis};
use crate::show::Described;
use crate::show::pg::Field;

const MIN_LEAK: usize = 8;

/// Which side sent a list of headers or a body.
#[derive(Clone, Copy, PartialEq, Eq)]
enum From {
    /// The replayed request: the app reads it, so its credentials stay as placeholders.
    Inbound,
    /// A call of the app. Replay only compares it, so any text can stand for it.
    App,
    Backend,
}

/// Headers that say how to read a body. They hold no data.
const FORMAT: [&str; 8] = [
    "content-type",
    "content-encoding",
    "content-length",
    "transfer-encoding",
    "accept",
    "accept-encoding",
    "cache-control",
    "retry-after",
];
/// Headers of proxies and of the internal network.
const INTERNAL: [&str; 25] = [
    "host",
    "forwarded",
    "via",
    "referer",
    "origin",
    "server",
    "x-forwarded",
    "x-real-ip",
    "x-client",
    "true-client",
    "x-cluster",
    "x-original",
    "x-internal",
    "x-envoy",
    "x-request-id",
    "x-correlation",
    "x-b3",
    "x-amz",
    "x-amzn",
    "x-cloud",
    "x-vercel",
    "cf-",
    "fly-",
    "trace",
    "x-reproit",
];

/// The capture with synthetic values.
///
/// # Errors
/// The capture has a protocol or a part that cannot be made safe.
pub fn scrub(
    capture: &Capture,
    fields: &[String],
    headers: &[String],
    keep: &Keep,
) -> Result<Capture> {
    scrub_with_notes(capture, fields, headers, keep).map(|(out, _)| out)
}

/// The capture with synthetic values and the notes about them.
///
/// # Errors
/// As for [`scrub`].
pub fn scrub_with_notes(
    capture: &Capture,
    fields: &[String],
    headers: &[String],
    keep: &Keep,
) -> Result<(Capture, Notes)> {
    ensure!(
        capture.answers.is_empty(),
        "this check has stored answers, which an export cannot hold. Export the capture before \
         you keep it with --answer"
    );
    let fields: Vec<String> =
        fields.iter().cloned().chain(PRIVATE.iter().map(|name| (*name).to_owned())).collect();
    // The file holds each body that replay serves decoded, so its values can be replaced.
    let capture = &unpacked(capture)?;
    let mut s = Scrubber::new(Redactor::new(headers, &fields), keep);
    s.known = Known::long_of(capture);
    // A later value can say that an earlier number is private, so the first pass runs twice.
    s.capture(capture)?;
    s.capture(capture)?;
    s.rewrite();
    let out = s.capture(capture)?;
    s.check(&out, &capture.kept_secrets)?;
    Ok((out, s.notes))
}

impl Scrubber {
    fn capture(&mut self, from: &Capture) -> Result<Capture> {
        let mut out = from.clone();
        let described = Described::read(from.support.iter().chain(&from.boot).chain(&from.effects));
        for (list, phase) in
            [(&mut out.support, "setup"), (&mut out.boot, "startup"), (&mut out.effects, "request")]
        {
            for (at, effect) in list.iter_mut().enumerate() {
                let known = described.of(effect);
                let protocol = effect.call.protocol().key_prefix();
                self.effect(effect, known.map(Vec::as_slice)).with_context(|| {
                    format!("cannot export {phase} call {} ({protocol})", at + 1)
                })?;
            }
        }
        self.request(&mut out.request).context("cannot export the request")?;
        if let Some(job) = &mut out.job {
            job.name = self.name(&job.name);
            self.headers(&mut job.metadata, From::Inbound);
            job.payload = self.body(&[], &job.payload, From::Inbound)?;
        }
        if let Some(response) = &mut out.outcome.response {
            let headers = response.headers.clone();
            response.body = self.body(&headers, &response.body, From::Inbound)?;
            self.headers(&mut response.headers, From::Backend);
            fit_length(&mut response.headers, &response.body);
        }
        out.outcome.capture_reason = out.outcome.capture_reason.map(|text| self.opaque(&text));
        out.outcome.error = out.outcome.error.map(|error| self.error(&error));
        for uuid in &mut out.ticks.uuid {
            *uuid = self.text("", uuid);
        }
        for value in &mut out.ticks.auth {
            *value = self.any("", value);
        }
        let values = std::mem::take(&mut out.ticks.values);
        for (name, mut list) in values {
            let shown = if name.starts_with("reproit:") { name } else { self.value_name(&name) };
            for value in &mut list {
                *value = self.any(&shown, value);
            }
            out.ticks.values.insert(shown, list);
        }
        super::file::without_env(&mut out);
        out.kept_secrets.clear();
        out.op_id = OpId::try_from("export".to_owned()).map_err(|err| anyhow::anyhow!("{err}"))?;
        (out.trace_id, out.parent_op_id, out.service, out.name) = (None, None, None, None);
        Ok(out)
    }

    fn any(&mut self, name: &str, value: &Value) -> Value {
        let list = Value::Array(vec![value.clone()]).to_string();
        let new = self.json(name, &list).and_then(|text| serde_json::from_str::<Value>(&text).ok());
        new.and_then(|mut list| Some(list.get_mut(0)?.take())).unwrap_or(Value::Null)
    }

    fn error(&mut self, error: &ErrorIdentity) -> ErrorIdentity {
        // `handler (~/app/server.js:22)` or `server.js:22`.
        let frame = error.frame.as_ref().and_then(|frame| {
            let file = frame.trim_end_matches(')').rsplit(['/', '\\', '(', ' ']).next()?;
            let (name, line) = file.split_once(':').unwrap_or((file, ""));
            let line = line.split(':').next().filter(|line| is_digits(line));
            let shown = self.is_name(name).then(|| name.to_owned())?;
            Some(line.map_or(shown.clone(), |line| format!("{shown}:{line}")))
        });
        ErrorIdentity {
            kind: self.error_kind(&error.kind),
            message: self.opaque(&error.message),
            frame,
        }
    }

    fn request(&mut self, request: &mut HttpRequest) -> Result<()> {
        request.body = self.body(&request.headers, &request.body, From::Inbound)?;
        self.headers(&mut request.headers, From::Inbound);
        fit_length(&mut request.headers, &request.body);
        request.target = if request.method == "JOB" {
            format!("/{}", self.name(request.target.trim_start_matches('/')))
        } else {
            self.target(&request.target)
        };
        Ok(())
    }

    fn headers(&mut self, headers: &mut Vec<(String, String)>, from: From) {
        headers.retain(|(name, _)| {
            let name = name.to_ascii_lowercase();
            let secret = self.is_credential(&name) && from != From::Inbound;
            !secret && !INTERNAL.iter().any(|start| name.starts_with(start))
        });
        for (name, value) in headers {
            let low = name.to_ascii_lowercase();
            if self.is_credential(&low) {
                *value = self.credential(&low, value);
            } else if !FORMAT.contains(&low.as_str()) {
                *name = self.name(name);
                *value = self.text(&low, value);
            } else if low == "content-type" {
                // The rest of the value can hold a name, except for the character set.
                let mime = value.split(';').next().unwrap_or_default().trim().to_owned();
                let utf8 = value.to_ascii_lowercase().contains("charset=utf-8");
                *value = if utf8 { mime + "; charset=utf-8" } else { mime };
            }
        }
    }

    /// A credential for an app that reads its form: the auth scheme and the cookie names stay.
    fn credential(&mut self, name: &str, value: &str) -> String {
        const SCHEMES: [&str; 6] = ["bearer", "basic", "digest", "token", "apikey", "negotiate"];
        if name == "cookie" {
            let cookies = value.split(';').map(|cookie| match cookie.trim().split_once('=') {
                Some((name, value)) => self.name(name) + "=" + &self.token(value),
                None => self.token(cookie.trim()),
            });
            return cookies.collect::<Vec<_>>().join("; ");
        }
        match value.split_once(' ') {
            Some((scheme, secret))
                if name.ends_with("authorization")
                    && SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) =>
            {
                format!("{scheme} {}", self.token(secret.trim()))
            }
            _ => self.token(value),
        }
    }

    fn is_credential(&self, name: &str) -> bool {
        const NAMES: [&str; 7] =
            ["authorization", "auth", "cookie", "csrf", "api-key", "session", "signature"];
        NAMES.iter().any(|part| name.contains(part)) || self.is_private(name)
    }

    fn body(&mut self, headers: &[(String, String)], body: &Body, from: From) -> Result<Body> {
        let mime = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("content-type"));
        let mime = mime.map_or("", |(_, v)| v.split(';').next().unwrap_or_default());
        let mime = mime.trim().to_ascii_lowercase();
        let binary = ["grpc", "proto", "octet-stream", "msgpack"].iter().any(|m| mime.contains(m));
        let text = body.as_text().filter(|text| !binary && plain_text(text.as_bytes()).is_some());
        let Some(text) = text.or(body.is_empty().then_some("")) else {
            ensure!(from == From::App, "the body is binary, so it cannot be made safe");
            let (Body::Text(raw) | Body::B64(raw)) = body;
            return Ok(Body::Text(self.opaque(raw)));
        };
        Ok(Body::Text(if mime == "application/x-www-form-urlencoded" {
            self.pairs(text)
        } else if let Ok(Value::String(inner)) = serde_json::from_str(text) {
            Value::from(self.text("", &inner)).to_string()
        } else {
            self.text("", text)
        }))
    }

    fn effect(&mut self, effect: &mut Effect, known: Option<&[Field]>) -> Result<()> {
        match (&mut effect.call, &mut effect.reply) {
            (
                Call::Http { method, url, headers, body },
                Reply::Http { headers: sent, body: reply, trailers, .. },
            ) => {
                ensure!(method.bytes().all(|b| b.is_ascii_alphabetic()), "the method is not valid");
                *body = self.body(headers, body, From::App)?;
                *reply = self.body(sent, reply, From::Backend)?;
                *url = self.url(url);
                headers.retain(|(name, _)| name.eq_ignore_ascii_case("content-type"));
                self.headers(headers, From::App);
                self.headers(sent, From::Backend);
                fit_length(sent, reply);
                self.headers(trailers, From::Backend);
            }
            (Call::Postgres { steps }, Reply::Postgres { wire }) => {
                let any = steps.iter().any(|step| step.execute);
                let ran = steps.iter().filter(|step| step.execute || !any);
                let sql = ran.map(|step| step.sql.as_str()).collect::<Vec<_>>().join(";\n");
                let catalog =
                    !steps.is_empty() && steps.iter().all(|s| is_session_sql(&s.sql, false));
                let source = Source { sql: &sql, mysql: false, catalog };
                *wire = Body::from_bytes(&pg::reply(self, &wire.to_bytes()?, &source, known)?);
                for PgStep { sql, params, .. } in steps {
                    let (new, private) = self.sql(sql, false);
                    *sql = new;
                    self.params(params, private, false)?;
                }
            }
            (Call::Mysql { sql, params, execute }, Reply::Mysql { wire }) => {
                let source = Source { sql, mysql: true, catalog: is_catalog(sql) };
                let new = mysql::reply(self, &wire.to_bytes()?, &source, *execute)?;
                *wire = Body::from_bytes(&new);
                let (new, private) = self.sql(sql, true);
                *sql = new;
                self.params(params, private, true)?;
            }
            (Call::Redis { args }, Reply::Redis { wire }) => {
                *wire = Body::from_bytes(&redis::reply(self, &wire.to_bytes()?, args)?);
                redis::args(self, args);
            }
            _ => bail!("export supports HTTP, Postgres, MySQL, and Redis, and not this protocol"),
        }
        effect.key = effect.call.key();
        Ok(())
    }

    /// The parameters of a statement. Replay only compares them, so a placeholder can stand for a
    /// value of any type. A short number stays, because it tells two equal statements apart.
    fn params(&mut self, params: &mut [Option<Body>], private: bool, little: bool) -> Result<()> {
        for param in params.iter_mut().flatten() {
            let bytes = param.to_bytes()?;
            let text = plain_text(&bytes);
            let number = match text {
                Some(_) => None,
                None if bytes.len() <= 2 => Some(0),
                None => integer(&bytes, little),
            };
            if number.is_some_and(|n| n.unsigned_abs() < 10_000_000) && !private {
                continue;
            }
            *param = Body::Text(match text {
                Some(text) if private => self.private_text(text),
                Some(text) => self.text("", text),
                None if bytes.len() == 16 => {
                    let uuid = crate::show::bytes::uuid(&bytes).unwrap_or_default();
                    let new = pg::parse_uuid(&self.text("", &uuid)).unwrap_or_default();
                    *param = Body::from_bytes(&new);
                    continue;
                }
                None => {
                    let (Body::Text(raw) | Body::B64(raw)) = &*param;
                    self.opaque(raw)
                }
            });
        }
        Ok(())
    }

    /// A short private number has no shape that the matcher knows, so it becomes a text.
    fn private_text(&mut self, text: &str) -> String {
        let new = self.value("", text, true);
        let short = new.len() < 8 && !new.starts_with("str_");
        if short { self.opaque(text) } else { new }
    }

    /// The last check: no email, token, or ID that was replaced is still in the file.
    fn check(&self, capture: &Capture, secrets: &BTreeMap<String, String>) -> Result<()> {
        let mut text = serde_json::to_string(capture)?.to_lowercase();
        for effect in capture.support.iter().chain(&capture.boot).chain(&capture.effects) {
            let (Reply::Postgres { wire } | Reply::Mysql { wire } | Reply::Redis { wire }) =
                &effect.reply
            else {
                continue;
            };
            text += &String::from_utf8_lossy(&wire.to_bytes()?).to_lowercase();
        }
        let secrets = secrets.keys().filter(|secret| !self.is_kept(secret));
        let private = self.replaced().iter().chain(secrets);
        let left: Vec<&String> = private
            .filter(|value| {
                let value = value.to_lowercase();
                let certain = value.contains(|c: char| c.is_ascii_digit() || c == '@');
                value.len() >= MIN_LEAK && certain && text.contains(&value)
            })
            .collect();
        if !left.is_empty() {
            return Err(PrivateLeft { places: self.notes.places(left.into_iter()) }.into());
        }
        Ok(())
    }
}

fn integer(bytes: &[u8], little: bool) -> Option<i64> {
    let four = bytes.try_into().ok();
    let eight = bytes.try_into().ok();
    if little {
        return four.map(i32::from_le_bytes).map(i64::from).or(eight.map(i64::from_le_bytes));
    }
    four.map(i32::from_be_bytes).map(i64::from).or(eight.map(i64::from_be_bytes))
}
