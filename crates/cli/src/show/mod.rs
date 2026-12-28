//! `reproit show <id>`: what a capture recorded, decoded. The request, each call with its rows or
//! its reply, and the outcome. It starts no app and opens no backend connection.
//!
//! The view is redacted again, because database replies are stored exact. See `mask.rs`.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;
use reproit_engine::{Hider, Redactor, has_unreadable, is_redacted};
use reproit_proxy::{ServerFrame, mssql_tokens::recorded_login, parse_server};
use reproit_record::{
    Body, Call, CallKey, Capture, CaptureId, Effect, MssqlKind, PgStep, Reply, collapse_sql,
};
use serde_json::{Map, Value, json};

use crate::commands::Done;
use crate::project::Project;

pub(crate) mod bytes;
pub(crate) mod mask;
pub(crate) mod masker;
mod mongo;
mod mssql;
pub(crate) mod mysql;
pub(crate) mod pg;
mod redis;
mod text;
pub(crate) mod tokens;

use bytes::{Column, Decoded, json_or_text, readable};
use mask::Statement;
use masker::{MASK, Masker, mask_claims, mask_tokens};
pub use text::render;

const MAX_ROWS: usize = 50;
const MAX_CALLS: usize = 200;
const MAX_TEXT_CHARS: usize = 2_000;

/// Shows one capture from the sink, or the kept check when the sink does not have it. `full`
/// lifts the limits on rows, calls, and long texts.
///
/// # Errors
/// The capture is in neither place, or it cannot be opened.
pub async fn show(project: &Project, id: &CaptureId, full: bool) -> Result<Done> {
    let (capture, source) = match project.load_capture(id).await {
        Ok(capture) => (capture, "sink"),
        Err(_) if project.check_path(id).is_file() => (project.load_check(id)?, "kept check"),
        Err(err) => return Err(err),
    };
    let mut json = view(capture, &project.redactor(), full);
    json["source"] = source.into();
    Ok(Done { text: text::render(&json), json, code: 0 })
}

/// The redacted view of `capture` as JSON.
#[must_use]
pub fn view(capture: Capture, redactor: &Redactor, full: bool) -> Value {
    masked_view(capture, redactor, full).0
}

/// The secrets that the view of `capture` hides.
#[must_use]
pub fn secrets(capture: Capture, redactor: &Redactor) -> BTreeSet<String> {
    masked_view(capture, redactor, true).1
}

fn masked_view(mut capture: Capture, redactor: &Redactor, full: bool) -> (Value, BTreeSet<String>) {
    // Redaction can change a statement and its key, so what depends on them is read first.
    let all = || capture.support.iter().chain(&capture.boot).chain(&capture.effects);
    let encrypted = all().any(is_encrypted_login);
    let described = Described::read(all());
    let known: Vec<(CallKey, Option<Vec<pg::Field>>)> = (capture.boot.iter())
        .chain(&capture.effects)
        .map(|e| (e.key.clone(), described.of(e).cloned()))
        .collect();
    let unreadable = has_unreadable(&capture);
    let masker = Masker::new(redactor, redactor.redact_shown(&mut capture));
    let by_token = serde_json::to_string(&capture).is_ok_and(|text| is_redacted(&text));
    let shown = Shown { masker: &masker, encrypted, by_token, full };
    let boot = capture.boot.len();
    let by_key: HashMap<String, &Effect> = (capture.boot.iter().chain(&capture.effects))
        .zip(&known)
        .map(|(effect, (key, _))| (key.to_string(), effect))
        .collect();
    let calls = capture.boot.iter().chain(&capture.effects).zip(known).enumerate();
    let max = if full { usize::MAX } else { MAX_CALLS };
    let calls: Vec<Value> = calls
        .take(max)
        .map(|(at, (effect, (key, fields)))| {
            let (call, reply) = shown.effect(effect, fields.as_deref());
            let phase = if at < boot { "startup" } else { "request" };
            json!({"n": at + 1, "phase": phase, "key": key, "call": call, "reply": reply})
        })
        .collect();
    let (headers, body) = capture.inbound();
    let outcome = &capture.outcome;
    let mut out = json!({
        "id": capture.id, "name": capture.name, "kind": capture.kind,
        "capture_status": capture.status, "recorded_at_ms": capture.recorded_at_ms,
        "service": capture.service, "trace_id": capture.trace_id,
        "request": {"method": capture.request.method, "target": capture.request.target,
            "headers": headers, "body": shown.body(headers, body)},
        "outcome": {"status": outcome.status, "error": outcome.shown_error()},
        "call_count": boot + capture.effects.len(), "calls": calls,
    });
    if let Some(response) = &outcome.response {
        out["outcome"]["response"] = json!({"status": response.status,
            "headers": response.headers, "body": shown.body(&response.headers, &response.body)});
    }
    if let Some(first) = capture.ticks.clock.first() {
        out["first_clock_ms"] = json!(first);
    }
    if !capture.ticks.auth.is_empty() {
        let mut claims = json!(capture.ticks.auth);
        mask_claims(&mut claims, &masker);
        out["verify_auth"] = claims;
    }
    // Random bytes of the shim are left out: they can be the bytes of a token.
    let values: Map<_, _> =
        capture.ticks.app_values().map(|(name, list)| (name.clone(), json!(list))).collect();
    if !values.is_empty() {
        let mut values = Value::Object(values);
        masker.value(&mut values);
        out["recorded_values"] = values;
    }
    if !capture.answers.is_empty() {
        let answers = capture.answers.iter().map(|(key, a)| {
            let key = key.to_string();
            let answer = shown.answer(a, by_key.get(&key).copied());
            (key, answer)
        });
        out["answers"] = Value::Object(answers.collect::<Map<_, _>>());
    }
    masker.echoes(&mut out);
    if unreadable {
        mask_unreadable(&mut out, redactor);
    }
    if !full {
        cut_texts(&mut out);
    }
    (out, masker.into_found())
}

/// A secret of a body that cannot be read can show in any other text of the capture. The
/// number, the key, and the phase of a call come from no body.
fn mask_unreadable(view: &mut Value, redactor: &Redactor) {
    let hider = Hider::new(redactor, &BTreeSet::new()).blind(true);
    for part in ["request", "outcome", "verify_auth", "recorded_values", "answers"] {
        if let Some(part) = view.get_mut(part) {
            hider.value(part);
        }
    }
    for call in view["calls"].as_array_mut().into_iter().flatten() {
        hider.value(&mut call["call"]);
        hider.value(&mut call["reply"]);
    }
}

fn is_encrypted_login(effect: &Effect) -> bool {
    let (Call::Mssql { kind: MssqlKind::Login, .. }, Reply::Mssql { wire }) =
        (&effect.call, &effect.reply)
    else {
        return false;
    };
    wire.to_bytes().is_ok_and(|wire| recorded_login(&wire).column_encryption)
}

/// The columns of each Postgres statement that a call described, for a reply without them.
pub(crate) struct Described(HashMap<String, Vec<pg::Field>>);

impl Described {
    pub(crate) fn read<'a>(all: impl Iterator<Item = &'a Effect>) -> Self {
        let mut known = HashMap::new();
        for effect in all {
            let Reply::Postgres { wire } = &effect.reply else { continue };
            let Some(sql) = only_sql(&effect.call).filter(|sql| !known.contains_key(sql)) else {
                continue;
            };
            let fields = wire.to_bytes().ok().and_then(|wire| pg::description(&wire));
            known.extend(fields.map(|fields| (sql, fields)));
        }
        Self(known)
    }

    pub(crate) fn of(&self, effect: &Effect) -> Option<&Vec<pg::Field>> {
        self.0.get(&only_sql(&effect.call)?)
    }
}

/// The SQL of a Postgres call when each of its steps has the same.
fn only_sql(call: &Call) -> Option<String> {
    let Call::Postgres { steps } = call else { return None };
    let first = collapse_sql(&steps.first()?.sql);
    steps.iter().all(|step| collapse_sql(&step.sql) == first).then_some(first)
}

/// What the views of all calls share.
struct Shown<'a> {
    masker: &'a Masker<'a>,
    encrypted: bool,
    /// The capture holds the placeholder of a secret.
    by_token: bool,
    full: bool,
}

impl Shown<'_> {
    /// What the SQL of a call says about secrets. `None` for a call without SQL.
    fn read(&self, call: &Call) -> Option<Statement> {
        let read = |sql: &str, mysql| Some(Statement::read(sql, mysql, self.masker));
        match call {
            Call::Postgres { steps } => {
                let all: Vec<&str> = ran(steps).map(|step| step.sql.as_str()).collect();
                read(&all.join(";\n"), false)
            }
            Call::Mysql { sql, .. } => read(sql, true),
            Call::Mssql { sql, .. } => read(sql, false),
            _ => None,
        }
    }

    fn effect(&self, effect: &Effect, known: Option<&[pg::Field]>) -> (Value, Value) {
        let mut call = effect.call.clone();
        let by_token = serde_json::to_string(&call).is_ok_and(|text| is_redacted(&text));
        let wire = reply_wire(&effect.reply);
        let statement = self.read(&call);
        if statement.is_none() {
            // `Statement` masks SQL. A pattern that ran first could cut the start of a literal, and
            // the rest of the literal would then read as SQL.
            self.masker.mask_call(&mut call);
        }
        let statement = statement.unwrap_or_default();
        let sql = |statement: &Statement, decoded: Option<Decoded>| {
            decoded.map_or_else(|| undecoded(&wire), |reply| self.rows(statement, reply, by_token))
        };
        match &call {
            Call::Http { method, url, headers, body } => {
                let body = self.body(headers, body);
                let call = json!({"method": method, "url": url, "headers": headers, "body": body});
                (call, self.http_reply(&effect.reply))
            }
            Call::Postgres { steps } => {
                let each = ran(steps).map(|step| {
                    let params = step.params.iter().map(|p| p.as_ref().map_or(Value::Null, raw));
                    self.statement(&statement, &step.sql, params)
                });
                let call = json!({"statements": each.collect::<Vec<_>>(), 
                    "executed": steps.iter().any(|step| step.execute)});
                (call, sql(&statement, pg::decode(&wire, known)))
            }
            Call::Mysql { sql: text, params, execute } => {
                let params = params.iter().map(|p| p.as_ref().map_or(Value::Null, raw));
                let each = self.statement(&statement, text, params);
                let call = json!({"statements": [each], "executed": execute});
                let reply = if *execute {
                    sql(&statement, mysql::decode(&wire))
                } else {
                    json!({"prepared": true})
                };
                (call, reply)
            }
            Call::Mssql { sql: text, params, .. } => {
                let params = params.iter().map(|p| match mssql::param(p) {
                    Value::Null => Value::Null,
                    _ if self.masker.blocks(&p.name) => MASK.into(),
                    value => value,
                });
                let each = self.statement(&statement, text, params);
                let call = json!({"statements": [each], "executed": true});
                (call, sql(&statement, mssql::decode(&wire, self.encrypted)))
            }
            Call::Redis { args } => {
                let (args, secret) = redis::args(args, self.masker);
                let reply = redis::decode(&wire).map(|mut value| {
                    redis::mask(&mut value, secret, by_token, self.masker);
                    json!({"value": value})
                });
                (json!({"args": args}), reply.unwrap_or_else(|| undecoded(&wire)))
            }
            Call::Mongo { db, command, doc } => {
                let doc = doc.to_bytes().ok().and_then(|bytes| mongo::document(&bytes));
                let names = doc.as_ref().map(|doc| mongo::aliases(doc, self.masker));
                let names = names.unwrap_or_default();
                let shown = doc.map(|doc| self.document(doc, command, &names));
                let call = json!({"db": db, "command": command, "document": shown});
                let reply = mongo::document(&wire).map(|doc| self.document(doc, "", &names));
                (call, reply.map_or_else(|| undecoded(&wire), |doc| json!({"document": doc})))
            }
            Call::Nats { .. } | Call::Amqp { .. } | Call::Kafka { .. } => {
                self.publish(&call, &wire, by_token)
            }
        }
    }

    /// A message to a broker, and the answer to a NATS request.
    fn publish(&self, call: &Call, wire: &[u8], by_token: bool) -> (Value, Value) {
        match call {
            Call::Nats { subject, headers, payload, request } => {
                let payload = self.body(headers, payload);
                let call = json!({"subject": subject, "headers": headers, "payload": payload,
                    "request": request});
                let reply = match parse_server(wire) {
                    Ok(Some((ServerFrame::Msg(message), _))) => {
                        let mut payload = readable(&message.payload);
                        if by_token {
                            mask_tokens(&mut payload);
                        }
                        self.masker.value(&mut payload);
                        json!({"payload": payload})
                    }
                    _ => undecoded(wire),
                };
                (call, reply)
            }
            Call::Amqp { exchange, routing_key, headers, body } => {
                let body = self.body(headers, body);
                let call = json!({"exchange": exchange, "routing_key": routing_key,
                    "headers": headers, "body": body});
                (call, undecoded(wire))
            }
            Call::Kafka { records } => {
                let part = |r: &Option<Body>, h: &[(String, String)]| {
                    r.as_ref().map_or(Value::Null, |body| self.body(h, body))
                };
                let records = records.iter().map(|r| {
                    json!({"topic": r.topic, "headers": r.headers,
                        "key": part(&r.key, &r.headers), "value": part(&r.value, &r.headers)})
                });
                (json!({"records": records.collect::<Vec<_>>()}), undecoded(wire))
            }
            _ => (Value::Null, undecoded(wire)),
        }
    }

    fn statement(
        &self,
        statement: &Statement,
        sql: &str,
        params: impl Iterator<Item = Value>,
    ) -> Value {
        let params = params.map(|mut value| {
            statement.mask_param(&mut value, self.masker);
            value
        });
        let sql = statement.shown(sql, self.masker);
        json!({"sql": sql, "params": params.collect::<Vec<_>>()})
    }

    fn rows(&self, statement: &Statement, mut reply: Decoded, by_token: bool) -> Value {
        statement.mask_reply(&mut reply, by_token, self.masker);
        let results = reply.results.into_iter().map(|mut set| {
            let mut out = Map::new();
            if let Some(columns) = &set.columns {
                let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
                let count = set.rows.len();
                let max = if self.full { count } else { MAX_ROWS };
                set.rows.truncate(max);
                out.insert("columns".into(), json!(names));
                out.insert("rows".into(), json!(set.rows));
                out.insert("row_count".into(), json!(count));
            }
            out.extend(set.command.map(|command| ("command".into(), json!(command))));
            out.extend(set.affected_rows.map(|count| ("affected_rows".into(), json!(count))));
            Value::Object(out)
        });
        let mut out = json!({"results": results.collect::<Vec<_>>()});
        if let Some(error) = reply.error {
            out["error"] = json!({"code": error.code, "message": error.message,
                "detail": error.detail});
        }
        if reply.unnamed {
            out["note"] = "the recorded reply does not name its columns, so values that can be \
                secrets are masked"
                .into();
        }
        out
    }

    fn document(&self, mut doc: Value, command: &str, aliases: &HashSet<String>) -> Value {
        self.masker.aliased(&mut doc, aliases);
        // Record time keeps BSON exact, so no placeholder marks a session ID here.
        if let Some(map) = doc.as_object_mut().filter(|_| self.by_token) {
            map.iter_mut()
                .filter(|(name, _)| *name != command && *name != "ns")
                .for_each(|(_, value)| mask_tokens(value));
        }
        doc
    }

    fn http_reply(&self, reply: &Reply) -> Value {
        let Reply::Http { status, headers, body, trailers } = reply else { return Value::Null };
        json!({"status": status, "headers": headers, "body": self.body(headers, body),
            "trailers": trailers})
    }

    fn body(&self, headers: &[(String, String)], body: &Body) -> Value {
        let mime = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("content-type"));
        let mime = mime.map_or(String::new(), |(_, value)| value.to_ascii_lowercase());
        // Redaction never reads these bodies, so only their size is safe.
        let opaque = ["application/grpc", "protobuf", "+proto"].iter().any(|t| mime.contains(t));
        match body.as_text().filter(|_| !opaque) {
            Some(text) => {
                let mut value = json_or_text(text);
                if !value.is_object() && !value.is_array() {
                    value = text.into();
                }
                self.masker.value(&mut value);
                value
            }
            None => format!("<{} bytes>", body.len()).into(),
        }
    }

    /// A kept answer for the call of `effect`. Rows have their names in another list, so the field
    /// rules cannot see them, and a Redis value has its name in the call.
    fn answer(&self, answer: &Value, effect: Option<&Effect>) -> Value {
        let call = effect.map(|effect| &effect.call);
        let mut answer = answer.clone();
        if let Some(Call::Redis { args }) = call {
            let (_, secret) = redis::args(args, self.masker);
            redis::mask(&mut answer, secret, false, self.masker);
        }
        let statement = call.and_then(|call| self.read(call)).unwrap_or_default();
        // Only the recorded reply of MySQL names the table column behind a view or an alias.
        let reply = effect.filter(|effect| matches!(effect.call, Call::Mysql { .. }));
        let reply = reply.and_then(|effect| mysql::decode(&reply_wire(&effect.reply)));
        let sets = reply.into_iter().flat_map(|reply| reply.results);
        let known: Vec<Column> = sets.filter_map(|set| set.columns).flatten().collect();
        let names = answer["columns"].as_array().into_iter().flatten();
        let names = names.map(|name| name.as_str().unwrap_or_default());
        let column = |name: &str| {
            let unknown = || Column { name: name.to_owned(), ..Column::default() };
            known.iter().find(|column| column.name == name).cloned().unwrap_or_else(unknown)
        };
        let columns: Vec<Column> = names.map(column).collect();
        let rows = answer.get_mut("rows").and_then(Value::as_array_mut).into_iter().flatten();
        for row in rows.filter_map(Value::as_array_mut) {
            statement.mask_answer(&columns, row, self.masker);
        }
        self.masker.value(&mut answer);
        answer
    }
}

/// The steps that ran, or all of them when the round trip only prepared a statement.
fn ran(steps: &[PgStep]) -> impl Iterator<Item = &PgStep> {
    let any = steps.iter().any(|step| step.execute);
    steps.iter().filter(move |step| step.execute || !any)
}

/// A message without an answer, such as a NATS publish, is recorded with an empty reply.
fn undecoded(wire: &[u8]) -> Value {
    if wire.is_empty() { Value::Null } else { json!({"undecoded_bytes": wire.len()}) }
}

fn raw(body: &Body) -> Value {
    body.to_bytes().map_or(Value::Null, |bytes| readable(&bytes))
}

fn reply_wire(reply: &Reply) -> Vec<u8> {
    let wire = match reply {
        Reply::Http { .. } => return Vec::new(),
        Reply::Postgres { wire }
        | Reply::Redis { wire }
        | Reply::Mysql { wire }
        | Reply::Mssql { wire }
        | Reply::Mongo { wire }
        | Reply::Nats { wire }
        | Reply::Amqp { wire }
        | Reply::Kafka { wire, .. } => wire,
    };
    wire.to_bytes().unwrap_or_default()
}

/// Cuts long texts, and says how long they are.
fn cut_texts(value: &mut Value) {
    match value {
        Value::String(text) => {
            let count = text.chars().count();
            if count > MAX_TEXT_CHARS {
                let head: String = text.chars().take(MAX_TEXT_CHARS).collect();
                *text = format!("{head}... ({count} characters, use --full)");
            }
        }
        Value::Array(items) => items.iter_mut().for_each(cut_texts),
        Value::Object(map) => map.values_mut().for_each(cut_texts),
        _ => {}
    }
}
