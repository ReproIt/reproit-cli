//! Default masking (decision 244): each string in a request, a response, a
//! database or cache call and its result, and a job message gets a mask,
//! unless it is clearly not personal data (`stays_raw`) or a `[redact] keep`
//! rule keeps it. It runs after the rules, the detector, and the scrub, so a
//! value that they masked keeps its mask. A default mask is not a subject.

use std::borrow::Cow;
use std::collections::BTreeSet;

use reproit_record::config::JsonPath;
use reproit_record::{Body, Call, Capture, Input, Outcome, System};
use serde_json::Value;

use super::json_text::default_spans;
use super::scrub::Secrets;
use super::{Paths, Redactor, is_masked, pii, scrub_value, sql, without_schema};

/// The longest token that stays raw: an enum value, a code, or an ID.
const TOKEN_CHARS: usize = 32;
/// The shortest random value that `made_from_random` looks for in a text: 8
/// bytes as hex, the shortest that `keep` replaces in other text.
const MIN_RANDOM_CHARS: usize = 16;
/// The parts of a URL or a form body that get a mask one by one.
const URL_DELIMITERS: [char; 5] = ['/', '?', '&', '=', '#'];

/// HTTP protocol headers. Their values are media types, encodings, dates,
/// and options that replay needs as they are, not personal data.
const PROTOCOL_HEADERS: &str = "accept accept-charset accept-encoding accept-language \
    accept-ranges age allow cache-control connection content-encoding content-language \
    content-length content-range content-type date etag expect expires host keep-alive \
    last-modified pragma range retry-after server te trailer transfer-encoding upgrade \
    user-agent vary via x-powered-by";

/// The fields of pino, winston, and `tracing` lines that are not app data,
/// and the message, whose words keep the rules of decision 257. The default
/// masking of log fields leaves them, and masks a `url` part by part.
const LOG_FIELDS: &str = "level time timestamp pid hostname reqId target method statusCode \
    responseTime msg message stack";

/// True when `text` stays raw by default: a token of at most 32 characters
/// of `[A-Za-z0-9_.-]` (so no `@`), white space only, a number, an ISO date
/// or time, a UUID, or a mask, which is never masked again.
pub fn stays_raw(text: &str) -> bool {
    is_plain(text) || is_masked(text)
}

/// `stays_raw` without masks: a value that is clearly not personal data.
pub fn is_plain(text: &str) -> bool {
    let token = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-');
    (text.len() <= TOKEN_CHARS && text.bytes().all(token))
        // An app checks for a blank value, so a mask would change its path.
        || text.trim().is_empty()
        || is_number(text)
        || is_iso_time(text)
        || is_uuid(text)
        || is_hex_bytes(text)
}

/// A decimal number of any length, as a database gives a `NUMERIC`.
fn is_number(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
    let some_digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    some_digits(whole) && some_digits(fraction)
}

/// `2026-12-07`, `10:30`, or `10:30:00.123`, or a date and a time with `T`
/// or a space between them. A time alone can have a sign and three hour
/// digits, as a MySQL `TIME` (`-838:59:58`).
fn is_iso_time(text: &str) -> bool {
    // Most text is no time: the shape is made only for text that can be one.
    let date_or_time = text.as_bytes().get(4) == Some(&b'-') || text.contains(':');
    if text.len() > 40 || !date_or_time {
        return false;
    }
    let nine = |c: char| if c.is_ascii_digit() { '9' } else { c };
    let shape: String = text.chars().map(nine).collect();
    match shape.strip_prefix("9999-99-99") {
        Some("") => true,
        Some(time) => time.strip_prefix(['T', 't', ' ']).is_some_and(is_time),
        None => {
            let time = shape.strip_prefix('-').unwrap_or(&shape);
            is_time(time) || time.strip_prefix('9').is_some_and(is_time)
        }
    }
}

/// The shape of `10:30`, `10:30:00`, or `10:30:00.123`, with a zone or not:
/// `Z`, `+01`, `+0100`, or `+01:00`.
fn is_time(shape: &str) -> bool {
    let sign = |rest: &str| rest.find(['Z', 'z', '+', '-']);
    let zone_at = shape.get(5..).and_then(sign);
    let (clock, zone) = shape.split_at(zone_at.map_or(shape.len(), |at| at + 5));
    let fraction = |f: &str| (1..=9).contains(&f.len()) && f.bytes().all(|b| b == b'9');
    let clock = match clock.split_once('.') {
        Some((seconds, f)) if seconds.len() == 8 && fraction(f) => seconds,
        Some(_) => return false,
        None => clock,
    };
    let zone = match zone.strip_prefix(['+', '-']) {
        Some(hours) => matches!(hours, "99" | "9999" | "99:99"),
        None => matches!(zone, "" | "Z" | "z"),
    };
    matches!(clock, "99:99" | "99:99:99") && zone
}

/// A UUID as `8-4-4-4-12` hex digits, also in braces or after `urn:uuid:`.
/// The 32 digits alone are a token.
fn is_uuid(text: &str) -> bool {
    let braced = text.strip_prefix('{').and_then(|t| t.strip_suffix('}'));
    let urn = || text.strip_prefix("urn:uuid:");
    let text = braced.or_else(urn).unwrap_or(text);
    let shape = "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx".bytes();
    let digit = |(b, s): (u8, u8)| (s == b'x' && b.is_ascii_hexdigit()) || (s != b'x' && b == s);
    text.len() == 36 && text.bytes().zip(shape).all(digit)
}

/// Bytes as a database gives them in a row or a parameter: `\x` and hex.
/// Their type sets their form (a blob, a time, an address), so a mask would
/// not decode in replay. Binary data stays, as a binary body does.
pub(super) fn is_hex_bytes(text: &str) -> bool {
    text.strip_prefix("\\x")
        .is_some_and(|hex| hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// One default masking pass over a capture or an outcome.
struct Pass<'a> {
    redactor: &'a Redactor,
    /// The capture's random forms, which replay needs raw (`Secrets::random`).
    random: &'a BTreeSet<String>,
    /// Each masked value, which then gets its mask in error texts too.
    masked: Secrets,
    /// True in a MongoDB result, where the driver reads a mask in a regular
    /// expression as a string, so the expression stays.
    typed: bool,
    /// True in a log line, whose `LOG_FIELDS` stay.
    log: bool,
}

impl Redactor {
    /// Default masking of a capture after the rules (decision 244).
    pub(super) fn default_capture(&self, capture: &mut Capture, random: &BTreeSet<String>) {
        let mut pass = self.pass(random);
        let mut renamed = Vec::new();
        for operation in capture.operations_mut() {
            if let Some((path, headers, body)) = operation.input.http_mut() {
                let name = operation.name.clone();
                let unrouted = name.split_once(' ').is_some_and(|(_, named)| {
                    named == path || path.split(['?', '#']).next() == Some(named)
                });
                pass.url(path);
                pass.headers(headers);
                if !self.rules.keep_bodies.contains(&name) {
                    pass.body(body);
                }
                pass.name(&mut operation.name, unrouted);
                renamed.push((name, operation.name.clone()));
            } else if let Input::Job { message } = &mut operation.input {
                pass.json(message, &self.keep.roots);
            }
            pass.outcome(&mut operation.outcome);
            for effect in &mut operation.effects {
                effect.parts_mut(|call, result| pass.effect(call, result));
            }
        }
        pass.outcome(&mut capture.expected);
        // The error route is the operation name, and the request ID a header.
        let route = |outcome: &mut Outcome| {
            if let Some(error) = &mut outcome.error
                && let Some((_, new)) = renamed.iter().find(|(old, _)| *old == error.route)
            {
                error.route.clone_from(new);
            }
        };
        capture.request_id = crate::buffer::request_id(&capture.target.input);
        route(&mut capture.expected);
        // An error text keeps its words, but not a value masked elsewhere.
        let scrub = pass.masked.into_scrub(self);
        for operation in capture.operations_mut() {
            route(&mut operation.outcome);
            scrub.error(&mut operation.outcome);
            for effect in &mut operation.effects {
                effect.parts_mut(|_, result| {
                    (result.get_mut("error")).map(|error| scrub_value(error, &scrub.everywhere))
                });
                effect.call_key = effect.call.key();
            }
        }
        scrub.error(&mut capture.expected);
    }

    pub(super) fn default_outcome(&self, outcome: &mut Outcome, random: &BTreeSet<String>) {
        let mut pass = self.pass(random);
        pass.outcome(outcome);
        pass.masked.into_scrub(self).error(outcome);
    }

    /// Default masking of the fields of a structured log line (decision
    /// 294): a JSON object line (`name` empty), or one `name=value` of text.
    pub(super) fn default_log(&self, name: &str, value: &mut Value) {
        let random = BTreeSet::new();
        let mut pass = self.pass(&random);
        pass.log = true;
        pass.field(name, value);
    }

    fn pass<'a>(&'a self, random: &'a BTreeSet<String>) -> Pass<'a> {
        Pass {
            redactor: self,
            random,
            masked: Secrets::default(),
            typed: false,
            log: false,
        }
    }
}

impl<'a> Pass<'a> {
    /// The keep rules, borrowed from the redactor and not from the pass.
    fn keep(&self) -> &'a Paths {
        &self.redactor.keep
    }

    fn outcome(&mut self, outcome: &mut Outcome) {
        self.headers(&mut outcome.headers);
        self.body(&mut outcome.body);
        outcome.body_digest = outcome.body.digest();
    }

    fn headers(&mut self, headers: &mut [(String, String)]) {
        for (name, value) in headers.iter_mut() {
            self.header(name, value);
        }
    }

    /// A credential header keeps its rule: its scheme and cookie names stay.
    fn header(&mut self, name: &str, value: &mut String) {
        let lower = name.to_ascii_lowercase();
        let prefixed = |prefix: &&str| lower.starts_with(prefix);
        let protocol = PROTOCOL_HEADERS.split_whitespace().any(|h| h == lower)
            || ["access-control-", "sec-", "if-"].iter().any(prefixed);
        if !protocol && !self.redactor.secret_header(name) {
            self.text(value);
        }
    }

    fn body(&mut self, body: &mut Body) {
        match body {
            Body::Json { value } => self.json(value, &self.keep().roots),
            Body::Text { text } if is_form(text) => *text = self.parts(text),
            Body::Text { text } => self.text(text),
            Body::Empty | Body::Base64 { .. } | Body::Digest { .. } => {}
        }
    }

    /// A database or cache call keeps the keep rules by name at any depth,
    /// as a row or a MySQL `SET ?` object has its columns as keys.
    fn effect(&mut self, call: &mut Call, result: &mut Value) {
        let keep = self.keep();
        match call {
            Call::Http {
                url, headers, body, ..
            } => {
                self.url(url);
                self.headers(headers);
                self.body(body);
                return self.http_result(result);
            }
            Call::Database {
                system,
                sql,
                params,
            } => {
                // A MongoDB command has no positional parameter.
                let named = sql::param_names(*system, sql);
                let kept = |at: usize| named.iter().any(|&(i, c)| i == at && keep.names(c));
                for (_, param) in params.iter_mut().enumerate().filter(|(at, _)| !kept(*at)) {
                    self.json(param, &keep.any_depth);
                }
                self.typed = *system == System::Mongodb;
            }
            Call::Cache { command, args } => {
                let values = cache_values(command);
                for (_, arg) in args.iter_mut().enumerate().filter(|(at, _)| values(*at)) {
                    self.json(arg, &keep.any_depth);
                }
            }
            _ => return,
        }
        // Column metadata is schema, not data (`without_schema`).
        without_schema(call, result, |result| {
            if let Some(ok) = result.get_mut("ok") {
                self.json(ok, &keep.any_depth);
            }
        });
        self.typed = false;
    }

    fn http_result(&mut self, result: &mut Value) {
        // A client checks the body against a checksum header. Neither a
        // masked checksum nor one of the raw body holds for a masked body,
        // so the header goes, and the client checks nothing.
        let list = result.pointer_mut("/ok/headers");
        if let Some(list) = list.and_then(Value::as_array_mut) {
            list.retain_mut(|pair| match pair.as_array_mut().map(Vec::as_mut_slice) {
                Some([Value::String(name), Value::String(value)]) => {
                    self.header(name, value);
                    !(is_checksum_header(name) && is_masked(value))
                }
                _ => true,
            });
        }
        if let Some(body) = result.pointer_mut("/ok/body")
            && let Ok(mut parsed) = serde_json::from_value::<Body>(body.clone())
        {
            self.body(&mut parsed);
            *body = serde_json::to_value(parsed).unwrap_or(Value::Null);
        }
    }

    /// Masks `value` except where `keep` points: the kept values are taken
    /// out first and put back after.
    fn json(&mut self, value: &mut Value, keep: &[JsonPath]) {
        let mut kept: Vec<Vec<Value>> = Vec::with_capacity(keep.len());
        for path in keep {
            let mut taken = Vec::new();
            path.visit_mut(value, &mut |found| taken.push(found.take()));
            kept.push(taken);
        }
        self.walk(value);
        for (path, taken) in keep.iter().zip(kept).rev() {
            let mut taken = taken.into_iter();
            path.visit_mut(value, &mut |f| *f = taken.next().unwrap_or(Value::Null));
        }
    }

    fn walk(&mut self, value: &mut Value) {
        match value {
            Value::String(text) => self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.walk(item)),
            // Binary data stays, as a binary body does: a MongoDB `$binary`
            // and the `$bytes` of a TypeScript row. A mask would not decode.
            Value::Object(map) if map.contains_key("$binary") || map.contains_key("$bytes") => {}
            Value::Object(map) if self.typed && map.contains_key("$regularExpression") => {}
            // `$keys` holds the key order of a MongoDB document: names, not data.
            Value::Object(map) => (map.iter_mut())
                .filter(|(key, _)| *key != "$keys")
                .for_each(|(key, item)| self.field(key, item)),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// A log line keeps its `LOG_FIELDS` and `[redact] keep` by name.
    fn field(&mut self, key: &str, item: &mut Value) {
        let listed = || LOG_FIELDS.split_whitespace().any(|field| field == key);
        if self.log && (self.keep().names(key) || listed()) {
            return;
        }
        match item {
            Value::String(url) if self.log && key == "url" => self.url(url),
            item => self.walk(item),
        }
    }

    /// Masks a string that does not stay raw. JSON text keeps its form, and
    /// only its string values get masks.
    fn text(&mut self, text: &mut String) {
        if stays_raw(text) || self.made_from_random(text) {
            return;
        }
        let Some(spans) = default_spans(text, &self.keep().names) else {
            *text = self.mask(text);
            return;
        };
        for (span, value) in spans.into_iter().rev() {
            if !self.made_from_random(&value) {
                text.replace_range(span, &Value::String(self.mask(&value)).to_string());
            }
        }
    }

    /// True for a random value of the capture, or a key or a path that the
    /// app made from one (`todos/7/<uuid>`): with the random values taken
    /// out, the parts between `/` and `:` are plain. `keep` gives each
    /// random value a fresh one, which must replace it here too.
    fn made_from_random(&self, text: &str) -> bool {
        let mut rest = Cow::Borrowed(text);
        for random in self.random.iter().filter(|r| r.len() >= MIN_RANDOM_CHARS) {
            if rest.contains(random.as_str()) {
                rest = Cow::Owned(rest.replace(random.as_str(), "/"));
            }
        }
        matches!(rest, Cow::Owned(_)) && rest.split(['/', ':']).all(is_plain)
    }

    fn mask(&mut self, text: &str) -> String {
        self.masked.add(text, false);
        self.redactor.mask(text)
    }

    /// The path, the query, and the fragment of a URL get masks part by
    /// part. The scheme and the host stay.
    fn url(&mut self, url: &mut String) {
        let host = url.find("://").map(|at| at + 3);
        let path = |at: usize| url[at..].find(['/', '?', '#']).map(|end| at + end);
        let path_at = host.map_or(0, |at| path(at).unwrap_or(url.len()));
        let parts = self.parts(&url[path_at..]);
        url.replace_range(path_at.., &parts);
    }

    /// An operation name is code only as a route template. Without a route
    /// it is the request path (`unrouted`), and its parts get the masks of the
    /// path. In a template, a parameter (`:id`, `{id}`, `*`) is code.
    fn name(&mut self, name: &mut String, unrouted: bool) {
        let Some((method, path)) = name.split_once(' ') else {
            return;
        };
        let param = |part: &str| !unrouted && part.starts_with([':', '{', '*']);
        let parts = (path.split_inclusive('/')).map(|part| {
            if param(part) {
                part.to_owned()
            } else {
                self.parts(part)
            }
        });
        *name = format!("{method} {}", parts.collect::<String>());
    }

    /// Each part between `URL_DELIMITERS` of a URL path or a form body: the
    /// mask of its decoded text, with each delimiter in the mask encoded. A
    /// name before `=` stays.
    fn parts(&mut self, text: &str) -> String {
        let each = text.split_inclusive(URL_DELIMITERS).map(|part| {
            let raw = part.trim_end_matches(URL_DELIMITERS);
            let decoded = pii::url_text(raw);
            let name = part.ends_with('=');
            if name || stays_raw(&decoded) || self.made_from_random(&decoded) {
                return part.to_owned();
            }
            let mut mask = self.mask(&decoded);
            for byte in URL_DELIMITERS {
                mask = mask.replace(byte, &format!("%{:02X}", u32::from(byte)));
            }
            mask + &part[raw.len()..]
        });
        each.collect()
    }
}

/// A header with a checksum of the body: S3, Google Cloud Storage, Azure.
fn is_checksum_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-amz-checksum-")
        || ["content-md5", "x-goog-hash", "x-ms-content-crc64"].contains(&name.as_str())
}

/// Text with no white space whose `&` parts each hold `=` is a form body.
fn is_form(text: &str) -> bool {
    !text.starts_with(['{', '['])
        && !text.contains(char::is_whitespace)
        && text.split('&').all(|pair| pair.contains('='))
}

/// Which arguments of a cache command are values. Keys and hash fields
/// stay, so seeded replay writes the keys that the app reads.
fn cache_values(command: &str) -> impl Fn(usize) -> bool {
    let command = command.to_ascii_uppercase();
    move |at| match command.as_str() {
        "MGET" | "DEL" | "UNLINK" | "EXISTS" | "TOUCH" | "WATCH" | "HGET" | "HMGET" | "HDEL"
        | "HEXISTS" | "HSTRLEN" => false,
        "MSET" | "MSETNX" => at % 2 == 1,
        "HSET" | "HMSET" | "HSETNX" => at >= 2 && at % 2 == 0,
        _ => at >= 1,
    }
}
