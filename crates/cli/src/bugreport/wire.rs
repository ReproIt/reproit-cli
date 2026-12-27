//! The shape of a capture: which messages went over the wire, without what they said.
//!
//! A call key is left out, because it holds a digest of the values, and a short value can be
//! found from its digest.

use std::collections::BTreeSet;

use reproit_engine::Redactor;
use reproit_proxy::pg_frame;
use reproit_record::{Call, Capture, Effect, PgStep, Protocol, Reply};
use serde_json::{Value, json};

use super::sql::skeleton;

const MAX_WORD_CHARS: usize = 64;

pub fn capture(capture: &Capture, source: &str, redactor: &Redactor) -> Value {
    let all = || capture.boot.iter().chain(&capture.effects);
    let protocols: BTreeSet<Protocol> = all().map(|effect| effect.call.protocol()).collect();
    let calls = all().enumerate().map(|(at, effect)| {
        let mut call = call(effect, redactor);
        call["n"] = json!(at + 1);
        call["phase"] = if at < capture.boot.len() { "startup" } else { "request" }.into();
        call["protocol"] = json!(effect.call.protocol());
        call
    });
    let calls: Vec<Value> = calls.collect();
    let (headers, _) = capture.inbound();
    let (outcome, ticks) = (&capture.outcome, &capture.ticks);
    let response = outcome.response.as_ref();
    json!({
        "id": capture.id, "source": source, "format": capture.format,
        "kind": capture.kind, "capture_status": capture.status, "origin": capture.origin,
        "request": {"method": method(&capture.request.method), "header_names": names(headers)},
        "outcome": {"status": outcome.status, "has_error": outcome.shown_error().is_some(),
            "header_names": response.map(|r| names(&r.headers))},
        "ticks_summary": {"clock": ticks.clock.len(), "rand": ticks.rand.len(),
            "uuid": ticks.uuid.len(), "auth": ticks.auth.len(), "env_count": ticks.env.len(),
            "value_keys_count": ticks.app_values().count()},
        "protocols": protocols, "call_count": calls.len(), "calls": calls,
    })
}

fn call(effect: &Effect, redactor: &Redactor) -> Value {
    let sql = |text: &str| {
        let mut sql = skeleton(text, effect.call.protocol());
        redactor.text(&mut sql);
        sql
    };
    match (&effect.call, &effect.reply) {
        (
            Call::Http { method: verb, headers, .. },
            Reply::Http { status, headers: reply, trailers, .. },
        ) => {
            json!({"method": method(verb), "header_names": names(headers), "status": status,
                "reply_header_names": names(reply), "reply_trailer_names": names(trailers)})
        }
        (Call::Postgres { steps }, Reply::Postgres { wire }) => {
            let wire = wire.to_bytes().unwrap_or_default();
            let (tags, column_oids) = pg_reply(&wire);
            let statements = steps.iter().map(
                |step| json!({"sql": sql(&step.sql), "client_messages": pg_client(step, &tags)}),
            );
            json!({"statements": statements.collect::<Vec<_>>(), "column_oids": column_oids,
                "reply_messages": pg_names(&tags)})
        }
        (Call::Mysql { sql: text, params, execute }, Reply::Mysql { wire }) => {
            let command = match (execute, params.is_empty()) {
                (false, _) => "0x16 COM_STMT_PREPARE",
                (true, false) => "0x17 COM_STMT_EXECUTE",
                (true, true) => "0x03 COM_QUERY or 0x17 COM_STMT_EXECUTE",
            };
            // A packet starts with its length in 3 bytes and its number.
            let reply = match wire.to_bytes().unwrap_or_default().get(4) {
                None => Value::Null,
                Some(0x00) => "OK".into(),
                Some(0xFF) => "ERR".into(),
                Some(_) => "result set".into(),
            };
            json!({"command": command, "sql": sql(text), "reply": reply})
        }
        (Call::Mssql { kind, sql: text, .. }, _) => json!({"command": kind, "sql": sql(text)}),
        (Call::Redis { args }, _) => {
            let verb = args.first().and_then(|arg| arg.as_text()).unwrap_or_default();
            json!({"command": word(verb).to_uppercase()})
        }
        (Call::Mongo { command, .. }, _) => json!({"command": word(command)}),
        (Call::Nats { headers, request, .. }, _) => {
            let command = if *request { "PUB with a reply subject" } else { "PUB" };
            json!({"command": command, "header_names": names(headers)})
        }
        (Call::Amqp { headers, .. }, _) => {
            json!({"command": "Basic.Publish", "header_names": names(headers)})
        }
        (Call::Kafka { records }, _) => {
            let headers = records.iter().flat_map(|record| &record.headers);
            json!({"command": "Produce", "header_names": names(headers)})
        }
        // `Effect::validate` refuses a reply of another protocol.
        _ => json!({}),
    }
}

/// `text` when it reads as a command or a header name.
fn word(text: &str) -> &str {
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    let fits = (1..=MAX_WORD_CHARS).contains(&text.len()) && text.bytes().all(ok);
    if fits { text } else { "<other>" }
}

fn method(text: &str) -> &str {
    const METHODS: [&str; 9] =
        ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "QUERY", "JOB"];
    METHODS.into_iter().find(|m| m.eq_ignore_ascii_case(text)).unwrap_or("<other>")
}

fn names<'a>(headers: impl IntoIterator<Item = &'a (String, String)>) -> Vec<String> {
    let names = headers.into_iter().map(|(name, _)| word(name).to_ascii_lowercase());
    names.collect::<BTreeSet<_>>().into_iter().collect()
}

/// The type of each reply message, and the type OID of each column by row description.
fn pg_reply(mut wire: &[u8]) -> (Vec<u8>, Vec<Vec<u32>>) {
    let (mut tags, mut oids) = (Vec::new(), Vec::new());
    while let Ok(Some((frame, used))) = pg_frame(wire) {
        tags.push(frame.tag);
        if frame.tag == b'T' {
            oids.extend(column_oids(&frame.body));
        }
        wire = &wire[used..];
    }
    (tags, oids)
}

/// Each column is its name with a zero byte, then 18 bytes: the table OID (4), the column number
/// (2), the type OID (4), and the length, the modifier, and the format (8).
fn column_oids(body: &[u8]) -> Option<Vec<u32>> {
    let (count, mut rest) = body.split_first_chunk::<2>()?;
    let mut oids = Vec::new();
    for _ in 0..u16::from_be_bytes(*count) {
        let end = rest.iter().position(|b| *b == 0)?;
        let field = rest.get(end + 1..end + 19)?;
        oids.push(u32::from_be_bytes(field[6..10].try_into().ok()?));
        rest = &rest[end + 19..];
    }
    Some(oids)
}

/// The client messages of a step. A capture keeps them only for a round trip that runs nothing.
/// For the others, the answers of the server show them.
fn pg_client(step: &PgStep, reply: &[u8]) -> Vec<&'static str> {
    if !step.execute {
        let name = |c| match c {
            'P' => "Parse",
            'B' => "Bind",
            'D' => "Describe",
            _ => "<other>",
        };
        return step.messages.chars().map(name).collect();
    }
    let extended = !step.params.is_empty() || reply.iter().any(|tag| b"12tn".contains(tag));
    if !extended {
        return vec!["Query"];
    }
    let mut out = vec!["Bind", "Execute"];
    if reply.iter().any(|tag| b"tnT".contains(tag)) {
        out.insert(1, "Describe");
    }
    if reply.contains(&b'1') {
        out.insert(0, "Parse");
    }
    out
}

/// The names of the reply messages. Equal ones in a row are one entry.
fn pg_names(tags: &[u8]) -> Vec<String> {
    let runs = tags.chunk_by(|a, b| a == b);
    let shown = runs.map(|run| {
        let name = match run[0] {
            b'1' => "ParseComplete",
            b'2' => "BindComplete",
            b'3' => "CloseComplete",
            b'T' => "RowDescription",
            b't' => "ParameterDescription",
            b'n' => "NoData",
            b'D' => "DataRow",
            b'C' => "CommandComplete",
            b's' => "PortalSuspended",
            b'I' => "EmptyQueryResponse",
            b'E' => "ErrorResponse",
            b'N' => "NoticeResponse",
            b'S' => "ParameterStatus",
            b'Z' => "ReadyForQuery",
            _ => "<other>",
        };
        if run.len() == 1 { name.to_owned() } else { format!("{name} x{}", run.len()) }
    });
    shown.collect()
}
