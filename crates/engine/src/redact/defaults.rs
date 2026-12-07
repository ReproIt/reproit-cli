//! Default masking (decision 244): each string in a request, a response, a
//! database or cache call and its result, and a job message gets a mask,
//! unless it is clearly not personal data (`stays_raw`) or a `[redact] keep`
//! rule keeps it. It runs after the rules, the detector, and the scrub, so a
//! value that they masked keeps its mask. A default mask is not a subject.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use reproit_record::config::{JsonPath, KeepRule};
use reproit_record::effect::is_secret_header;
use reproit_record::{Body, Call, Capture, Input, Outcome, System};
use serde_json::{Map, Value};

use super::json_text::default_spans;
use super::scrub::{MIN_SCRUB_CHARS, replace_all};
use super::{Redactor, is_masked, pii, sql};

/// The longest token that stays raw: an enum value, a code, or an ID.
const TOKEN_CHARS: usize = 32;
/// The shortest random value that `made_from_random` looks for in a text: 8 bytes
/// as hex, the shortest that `keep` replaces in other text.
const MIN_RANDOM_CHARS: usize = 16;

/// HTTP protocol headers. Their values are media types, encodings, dates,
/// and options that replay needs as they are, not personal data.
const PROTOCOL_HEADERS: &str = "accept accept-charset accept-encoding accept-language \
    accept-ranges age allow cache-control connection content-encoding content-language \
    content-length content-range content-type date etag expect expires host keep-alive \
    last-modified pragma range retry-after server te trailer transfer-encoding upgrade \
    user-agent vary via x-powered-by";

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
}

/// A decimal number of any length, as a database gives a `NUMERIC`.
fn is_number(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
    let some_digits = |part: &str| !part.is_empty() && digits_of(part.as_bytes());
    some_digits(whole) && some_digits(fraction)
}

/// Bytes as a database gives them in a row or a parameter: `\x` and hex.
/// Their type sets their form (a blob, a time, an interval, an address), so
/// a mask would not decode in replay. Binary data stays, as a binary body
/// does.
fn is_hex_bytes(text: &str) -> bool {
    text.strip_prefix("\\x")
        .is_some_and(|hex| hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// `2026-12-07`, `10:30`, or `10:30:00.123`, or a date and a time with `T`
/// or a space between them. A time can have a zone: `Z`, `+01`, `+0100`, or
/// `+01:00`. A time alone can have a sign and three hour digits, as a MySQL
/// `TIME` (`-838:59:58`).
fn is_iso_time(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = |part: &[u8]| part.iter().all(u8::is_ascii_digit);
    let date = |d: &[u8]| {
        d.len() == 10
            && digits(&d[..4])
            && digits(&d[5..7])
            && digits(&d[8..])
            && d[4] == b'-'
            && d[7] == b'-'
    };
    match bytes.get(10) {
        None if bytes.len() == 10 => date(bytes),
        Some(b'T' | b't' | b' ') => date(&bytes[..10]) && is_time(&bytes[11..]),
        _ => {
            let time = bytes.strip_prefix(b"-").unwrap_or(bytes);
            let hour_digits = time.iter().take_while(|b| b.is_ascii_digit()).count();
            (hour_digits == 3 && is_time(&time[1..])) || is_time(time)
        }
    }
}

fn is_time(bytes: &[u8]) -> bool {
    let two = |at: usize| bytes.get(at..at + 2).is_some_and(digits_of);
    if !(two(0) && bytes.get(2) == Some(&b':') && two(3)) {
        return false;
    }
    let mut at = 5;
    if bytes.get(at) == Some(&b':') {
        if !two(at + 1) {
            return false;
        }
        at += 3;
        if bytes.get(at) == Some(&b'.') {
            let rest = bytes.get(at + 1..).unwrap_or_default();
            let fraction = rest.iter().take_while(|b| b.is_ascii_digit()).count();
            if !(1..=9).contains(&fraction) {
                return false;
            }
            at += 1 + fraction;
        }
    }
    let zone = &bytes[at..];
    let hours = |z: &[u8]| z.len() >= 3 && matches!(z[0], b'+' | b'-') && digits_of(&z[1..3]);
    match zone {
        [] | [b'Z' | b'z'] => true,
        [_, _, _] => hours(zone),
        [_, _, _, m1, m2] | [_, _, _, b':', m1, m2] => hours(zone) && digits_of(&[*m1, *m2]),
        _ => false,
    }
}

fn digits_of(part: &[u8]) -> bool {
    part.iter().all(u8::is_ascii_digit)
}

/// A UUID as `8-4-4-4-12` hex digits, also in braces or after `urn:uuid:`.
/// The 32 digits alone are a token.
fn is_uuid(text: &str) -> bool {
    let braced = text.strip_prefix('{').and_then(|t| t.strip_suffix('}'));
    let text = braced
        .or_else(|| text.strip_prefix("urn:uuid:"))
        .unwrap_or(text);
    let dash = |at: usize| matches!(at, 8 | 13 | 18 | 23);
    text.len() == 36
        && (text.bytes().enumerate()).all(|(at, b)| {
            if dash(at) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// The `[redact] keep` rules in the forms that each place reads.
#[derive(Default)]
pub(super) struct Keep {
    /// JSON paths from the root of a body or a job message.
    paths: Vec<JsonPath>,
    /// The last name of each path, which applies at any depth in a database
    /// or cache value and in JSON text, as a field rule does.
    names: Vec<String>,
    /// `$..name` for each of `names`.
    deep: Vec<JsonPath>,
    columns: Vec<(String, String)>,
    /// Routes whose request bodies stay raw.
    bodies: Vec<String>,
}

impl Keep {
    pub(super) fn new(rules: &[KeepRule]) -> Keep {
        let mut keep = Keep::default();
        for rule in rules {
            match rule {
                KeepRule::Path(path) => keep.paths.push(path.clone()),
                KeepRule::Column { table, column } => {
                    keep.columns.push((table.clone(), column.clone()));
                }
                KeepRule::Body { route } => keep.bodies.push(route.clone()),
            }
        }
        keep.names = keep
            .paths
            .iter()
            .filter_map(JsonPath::last_field)
            .map(str::to_owned)
            .collect();
        let deep = |name: &String| JsonPath::try_from(format!("$..{name}")).ok();
        keep.deep = keep.names.iter().filter_map(deep).collect();
        keep
    }

    /// True when a rule keeps `column` of one of `tables`.
    fn column(&self, tables: &[&str], column: &str) -> bool {
        let table = |t: &String| tables.iter().any(|named| named.eq_ignore_ascii_case(t));
        (self.columns.iter()).any(|(t, c)| c.eq_ignore_ascii_case(column) && table(t))
    }
}

/// One default masking pass over a capture or an outcome.
pub(super) struct Pass<'a> {
    redactor: &'a Redactor,
    /// The capture's random forms, which replay needs raw (`Secrets::random`).
    random: &'a BTreeSet<String>,
    /// Each masked value long enough to replace inside error texts.
    masked: BTreeMap<String, String>,
    /// True in a MongoDB result, where a typed Extended JSON value stays.
    typed: bool,
}

impl<'a> Pass<'a> {
    pub(super) fn new(redactor: &'a Redactor, random: &'a BTreeSet<String>) -> Pass<'a> {
        Pass {
            redactor,
            random,
            masked: BTreeMap::new(),
            typed: false,
        }
    }

    pub(super) fn capture(mut self, capture: &mut Capture) {
        for operation in capture.operations_mut() {
            self.input(&operation.name, &mut operation.input);
            self.outcome(&mut operation.outcome);
            for effect in &mut operation.effects {
                self.effect(&mut effect.call, &mut effect.result);
            }
        }
        self.outcome(&mut capture.expected);
        // An error text keeps its words, but not a value masked elsewhere.
        let pairs = self.error_pairs();
        for operation in capture.operations_mut() {
            errors_of(&mut operation.outcome, &pairs);
            for effect in &mut operation.effects {
                if let Some(error) = effect.result.get_mut("error") {
                    super::scrub_value(error, &pairs);
                }
                effect.call_key = effect.call.key();
            }
        }
        errors_of(&mut capture.expected, &pairs);
    }

    pub(super) fn outcome_only(mut self, outcome: &mut Outcome) {
        self.outcome(outcome);
        errors_of(outcome, &self.error_pairs());
    }

    fn error_pairs(&self) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = self.masked.clone().into_iter().collect();
        pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        pairs
    }

    fn input(&mut self, route: &str, input: &mut Input) {
        match input {
            Input::Http {
                path,
                headers,
                body,
                ..
            } => {
                self.url(path);
                let mut kept = Body::Empty;
                let body = if self.keep().bodies.iter().any(|r| r == route) {
                    &mut kept
                } else {
                    body
                };
                self.message(headers, body);
            }
            Input::Job { message } => self.json(message, &self.keep().paths),
            Input::Startup {} | Input::Task {} | Input::Cron { .. } => {}
        }
    }

    fn outcome(&mut self, outcome: &mut Outcome) {
        self.message(&mut outcome.headers, &mut outcome.body);
        outcome.body_digest = outcome.body.digest();
    }

    fn message(&mut self, headers: &mut [(String, String)], body: &mut Body) {
        let extra = &self.redactor_rules().headers;
        for (name, value) in headers.iter_mut() {
            let lower = name.to_ascii_lowercase();
            let protocol = PROTOCOL_HEADERS.split_whitespace().any(|h| h == lower)
                || ["access-control-", "sec-", "if-"]
                    .iter()
                    .any(|p| lower.starts_with(p));
            // A credential header keeps its rule: its scheme and cookie names stay.
            let secret =
                is_secret_header(name) || extra.iter().any(|h| h.eq_ignore_ascii_case(name));
            if !protocol && !secret {
                self.text(value);
            }
        }
        match body {
            Body::Json { value } => self.json(value, &self.keep().paths),
            Body::Text { text } if is_form(text) => *text = self.pairs(text),
            Body::Text { text } => self.text(text),
            Body::Empty | Body::Base64 { .. } | Body::Digest { .. } => {}
        }
    }

    fn effect(&mut self, call: &mut Call, result: &mut Value) {
        match call {
            Call::Http {
                url, headers, body, ..
            } => {
                self.url(url);
                self.message(headers, body);
                self.http_result(result);
            }
            Call::Database {
                system: System::Mongodb,
                params,
                ..
            } => {
                for param in params.iter_mut() {
                    self.deep(param);
                }
                if let Some(ok) = result.get_mut("ok") {
                    self.typed = true;
                    self.deep(ok);
                    self.typed = false;
                }
            }
            Call::Database {
                system,
                sql,
                params,
            } => {
                let tables = sql::tables(*system, sql).unwrap_or_default();
                self.params(*system, sql, &tables, params);
                let kept = self.kept_columns(&tables, result);
                self.rows(result, &kept);
            }
            Call::Cache { command, args } => {
                let values = cache_values(command);
                for (_, arg) in args.iter_mut().enumerate().filter(|(at, _)| values(*at)) {
                    self.deep(arg);
                }
                if let Some(ok) = result.get_mut("ok") {
                    self.deep(ok);
                }
            }
            _ => {}
        }
    }

    fn http_result(&mut self, result: &mut Value) {
        let Some(ok) = result.get_mut("ok") else {
            return;
        };
        let mut headers: Vec<(String, String)> = Vec::new();
        let list = ok
            .get("headers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for pair in list.filter_map(Value::as_array) {
            if let [Value::String(name), Value::String(value)] = pair.as_slice() {
                headers.push((name.clone(), value.clone()));
            }
        }
        let parsed = ok.get("body").cloned().map(serde_json::from_value::<Body>);
        let mut body = match parsed {
            Some(Ok(body)) => body,
            _ => Body::Empty,
        };
        self.message(&mut headers, &mut body);
        if let Some(list) = ok.get_mut("headers").and_then(Value::as_array_mut) {
            let pairs = list.iter_mut().filter_map(Value::as_array_mut);
            let strings =
                pairs.filter(|p| matches!(p.as_slice(), [Value::String(_), Value::String(_)]));
            for (pair, (_, value)) in strings.zip(headers) {
                pair[1] = Value::String(value);
            }
            // A client checks the body against a checksum header. Neither
            // a masked checksum nor one of the raw body holds for a masked
            // body, so the header goes, and the client checks nothing.
            list.retain(|pair| match pair.as_array().map(Vec::as_slice) {
                Some([Value::String(name), Value::String(value)]) => {
                    !(is_checksum_header(name) && is_masked(value))
                }
                _ => true,
            });
        }
        if let Some(stored) = ok.get_mut("body").filter(|b| !b.is_null()) {
            *stored = serde_json::to_value(body).unwrap_or(Value::Null);
        }
    }

    /// Positional parameters, each with the column that the SQL text names.
    /// MySQL binds an object to one `?` as `column = value` pairs (`SET ?`).
    fn params(&mut self, system: System, sql: &str, tables: &[&str], params: &mut [Value]) {
        let named = sql::param_names(system, sql);
        let keep = self.keep();
        for (index, param) in params.iter_mut().enumerate() {
            let mut columns = named.iter().filter(|(at, _)| *at == index);
            if columns.any(|(_, column)| keep.column(tables, column)) {
                continue;
            }
            match param {
                Value::Object(pairs) if system == System::Mysql => {
                    for (column, value) in pairs.iter_mut() {
                        if !keep.column(tables, column) {
                            self.sql_value(value);
                        }
                    }
                }
                param => self.sql_value(param),
            }
        }
    }

    /// The result columns that a keep rule names: by their source table and
    /// column (`origins`), else by name in a statement on the rule's table.
    fn kept_columns(&self, tables: &[&str], result: &Value) -> Vec<String> {
        let keep = self.keep();
        if keep.columns.is_empty() {
            return Vec::new();
        }
        let ok = result.get("ok").unwrap_or(&Value::Null);
        let text =
            |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        let origins = ok.get("origins").and_then(Value::as_array);
        let from_origins = origins.into_iter().flatten().filter_map(|origin| {
            let (table, column) = (text(origin, "table")?, text(origin, "column")?);
            keep.column(&[table.as_str()], &column)
                .then(|| text(origin, "name"))?
        });
        let mut kept: Vec<String> = from_origins.collect();
        let rows = ok
            .get("rows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        let names = rows.filter_map(Value::as_object).flat_map(Map::keys);
        kept.extend(
            names
                .filter(|name| origins.is_none() && keep.column(tables, name))
                .cloned(),
        );
        kept
    }

    /// The rows and other parts of a database result. Column metadata
    /// (`origins`, `fields`, `types`) is schema, not data (`without_schema`).
    fn rows(&mut self, result: &mut Value, kept: &[String]) {
        let ok = match result.get_mut("ok") {
            Some(Value::Object(ok)) => ok,
            Some(other) => return self.walk(other),
            None => return,
        };
        for (key, value) in ok.iter_mut() {
            match key.as_str() {
                "origins" | "fields" | "types" => {}
                "rows" => {
                    for row in value.as_array_mut().into_iter().flatten() {
                        match row {
                            Value::Object(columns) => (columns.iter_mut())
                                .filter(|(name, _)| !kept.contains(name))
                                .for_each(|(_, value)| self.sql_value(value)),
                            row => self.sql_value(row),
                        }
                    }
                }
                _ => self.walk(value),
            }
        }
    }

    /// An SQL parameter or a value in a row, or an array of them.
    fn sql_value(&mut self, value: &mut Value) {
        match value {
            Value::String(text) if is_hex_bytes(text) => {}
            Value::Array(items) => items.iter_mut().for_each(|item| self.sql_value(item)),
            value => self.walk(value),
        }
    }

    /// A value whose keep rules apply by name at any depth.
    fn deep(&mut self, value: &mut Value) {
        self.json(value, &self.keep().deep);
    }

    /// The keep rules, borrowed from the redactor and not from the pass.
    fn keep(&self) -> &'a Keep {
        &self.redactor.keep
    }

    fn redactor_rules(&self) -> &'a reproit_record::config::Redact {
        &self.redactor.rules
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
            path.visit_mut(value, &mut |found| {
                *found = taken.next().unwrap_or(Value::Null);
            });
        }
    }

    fn walk(&mut self, value: &mut Value) {
        match value {
            Value::String(text) => self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.walk(item)),
            // Binary data stays, as a binary body does: a MongoDB `$binary`
            // and the `$bytes` of a TypeScript row. A mask would not decode.
            Value::Object(map) if map.contains_key("$binary") || map.contains_key("$bytes") => {}
            // The driver reads a mask in a typed value as a string, so a
            // regular expression, a timestamp, or code in a result stays.
            Value::Object(map) if self.typed && is_typed(map) => {}
            // `$keys` holds the key order of a MongoDB document: names, not data.
            Value::Object(map) => (map.iter_mut())
                .filter(|(key, _)| *key != "$keys")
                .for_each(|(_, item)| self.walk(item)),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// Masks a string that does not stay raw. JSON text keeps its form, and
    /// only its string values get masks.
    fn text(&mut self, text: &mut String) {
        if stays_raw(text) || self.made_from_random(text) {
            return;
        }
        match default_spans(text, &self.keep().names) {
            Some(spans) => {
                let mut out = text.clone();
                for (span, value) in spans.into_iter().rev() {
                    if !self.made_from_random(&value) {
                        let mask = Value::String(self.mask(&value)).to_string();
                        out.replace_range(span, &mask);
                    }
                }
                *text = out;
            }
            None => *text = self.mask(text),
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
        let mask = self.redactor.mask(text);
        if text.chars().count() >= MIN_SCRUB_CHARS {
            self.masked.insert(text.to_owned(), mask.clone());
        }
        mask
    }

    /// The path segments, query values, and fragment of a URL. The scheme and
    /// the host stay.
    fn url(&mut self, url: &mut String) {
        let (rest, fragment) = url.split_once('#').unwrap_or((url.as_str(), ""));
        let (base, query) = rest.split_once('?').unwrap_or((rest, ""));
        let host_end = base.find("://").map_or(0, |at| {
            at + 3 + base[at + 3..].find('/').unwrap_or(base.len() - at - 3)
        });
        let (head, path) = base.split_at(host_end);
        let (head, path, query, fragment) = (
            head.to_owned(),
            path.to_owned(),
            query.to_owned(),
            fragment.to_owned(),
        );
        let segments: Vec<String> = path.split('/').map(|s| self.part(s, "/")).collect();
        let mut out = head + &segments.join("/");
        if url.contains('?') {
            out = out + "?" + &self.pairs(&query);
        }
        if url.contains('#') {
            out = out + "#" + &self.part(&fragment, "/");
        }
        *url = out;
    }

    /// Each value of `name=value` pairs, as a query or a form body has them.
    fn pairs(&mut self, pairs: &str) -> String {
        let each = pairs.split('&').map(|pair| match pair.split_once('=') {
            Some((name, value)) => format!("{name}={}", self.part(value, "&/")),
            None => self.part(pair, "&/"),
        });
        each.collect::<Vec<_>>().join("&")
    }

    /// The mask of the decoded text of one part of a URL or a form body, with
    /// each byte of `stop` encoded, so the mask stays one part.
    fn part(&mut self, raw: &str, stop: &str) -> String {
        let decoded = pii::url_text(raw);
        if raw.is_empty() || stays_raw(&decoded) || self.made_from_random(&decoded) {
            return raw.to_owned();
        }
        let mut mask = self.mask(&decoded);
        for byte in stop.chars() {
            mask = mask.replace(byte, &format!("%{:02X}", u32::from(byte)));
        }
        mask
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

/// A MongoDB Extended JSON value with a type (`$regularExpression`).
fn is_typed(map: &Map<String, Value>) -> bool {
    const TYPES: &str = "$oid $date $numberLong $numberDouble $numberDecimal $numberInt \
        $regularExpression $timestamp $minKey $maxKey $code $symbol $dbPointer $uuid";
    map.keys()
        .any(|key| TYPES.split_whitespace().any(|t| t == key))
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

/// Replaces each masked value inside the error text of `outcome`.
fn errors_of(outcome: &mut Outcome, pairs: &[(String, String)]) {
    if let Some(error) = &mut outcome.error {
        error.message = replace_all(&error.message, pairs);
    }
}

impl Redactor {
    /// Default masking of a capture after the rules (decision 244).
    pub(super) fn default_capture(&self, capture: &mut Capture, random: &BTreeSet<String>) {
        Pass::new(self, random).capture(capture);
    }

    pub(super) fn default_outcome(&self, outcome: &mut Outcome, random: &BTreeSet<String>) {
        Pass::new(self, random).outcome_only(outcome);
    }
}
