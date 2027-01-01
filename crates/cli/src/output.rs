//! Human text for replay results and capture lists. JSON output is the serde form of the same
//! values, so this module holds only the text form.

use reproit_engine::{RecordStats, TxEquivalent, printable};
use reproit_record::{
    Body, Call, Capture, CaptureStatus, ErrorIdentity, Kind, collapse_sql, label,
};
use serde::Serialize;
use serde_json::Value;

use crate::behavior::Behavior;
use crate::queues::{self, QueueNote};
use crate::replay::{Report, Verdict};

/// The widest call description in a divergence line.
const MAX_CALL_CHARS: usize = 120;

/// `status 500: TypeError: boom at server.js:22`, or `status 200`.
#[must_use]
pub fn outcome_summary(status: Option<u16>, error: Option<&ErrorIdentity>) -> String {
    let status = status.map_or("no status".to_owned(), |status| format!("status {status}"));
    let Some(ErrorIdentity { kind, message, frame }) = error else { return status };
    let at = frame.as_ref().map_or(String::new(), |frame| format!(" at {frame}"));
    format!("{status}: {kind}: {message}{at}")
}

/// The text for `reproit <id>`.
#[must_use]
pub fn report_text(report: &Report) -> String {
    let id = &label(report.name.as_deref(), &report.id);
    if let (Verdict::Diverged, Some(div)) = (report.result, &report.diverged) {
        return divergence_text(id, div) + &side_notes(report);
    }
    let name = verdict_text(report);
    let summary = outcome_summary(report.status, report.error.as_ref());
    let crashed = match report.capture_status {
        CaptureStatus::ProcessCrashed => " (recorded as process_crashed)",
        CaptureStatus::Failed => "",
    };
    let items = report.behavior.iter().flat_map(Behavior::items);
    let items = items.fold(String::new(), |all, item| all + "\n  " + &item);
    let note = report.note.filter(|_| report.result == Verdict::Pass);
    let note = note.map_or(String::new(), |note| format!("\n  NOTE: {note}"));
    format!(
        "{id} {name}: {summary}{crashed}{}{note}{items}{}",
        warning_line(report),
        side_notes(report)
    )
}

/// The result name, with the status of a `fixed` that is a new client error. `fixed` alone reads
/// as a clean 2xx.
#[must_use]
pub fn verdict_text(report: &Report) -> String {
    match (report.result, report.status, &report.warning) {
        (Verdict::Fixed, Some(status), Some(_)) => format!("fixed (status {status}, client error)"),
        (verdict, _, _) => verdict.name().to_owned(),
    }
}

/// The warning of a report as an indented line of its own, or nothing.
#[must_use]
pub fn warning_line(report: &Report) -> String {
    report.warning.as_ref().map_or(String::new(), |why| format!("\n  WARNING: {why}"))
}

/// What replay did that the result does not say, each on an indented line of its own.
#[must_use]
pub fn side_notes(report: &Report) -> String {
    transaction_notes(report) + &queue_line(report)
}

/// The transaction commands that replay matched in another spelling, one indented line for each.
#[must_use]
pub fn transaction_notes(report: &Report) -> String {
    let line = |pair: &TxEquivalent| {
        let TxEquivalent { recorded, replayed, needs_server_defaults, calls } = pair;
        let s = if *calls == 1 { "" } else { "s" };
        let when = if *needs_server_defaults {
            " when the server, the database, and the role keep the default transaction modes. \
             Replay cannot check that"
        } else {
            ""
        };
        format!(
            "\n  NOTE: replay matched `{replayed}` to the recorded `{recorded}` ({calls} call{s}). \
             They are the same transaction command{when}"
        )
    };
    report.transaction_equivalents.iter().map(line).collect()
}

/// The messages that went to a queue stand-in, as an indented line of its own, or nothing.
fn queue_line(report: &Report) -> String {
    let Some(QueueNote { messages, variables }) = &report.queue else { return String::new() };
    let s = if *messages == 1 { "" } else { "s" };
    let names = queues::named(variables);
    format!(
        "\n  QUEUE: a local stand-in took {messages} message{s}, and nothing went to the real \
         queue{names}. Replay does not compare messages"
    )
}

fn divergence_text(id: &str, div: &Value) -> String {
    let answer = div["answer"].as_str().unwrap_or_default();
    let template = div["answer_template"].as_str().unwrap_or_default();
    let hint = div["hint"].as_str().map_or(String::new(), |hint| format!("\n  hint: {hint}"));
    let phase = if div["startup"] == true { "startup call" } else { "call" };
    format!(
        "{id} diverged: the code made a {phase} that production did not make (changed SQL, URL, \
         or parameters).\n  expected: {}\n  actual:   {}{hint}\n  If you expect it, edit the reply \
         and run:\n  answer: {template}\n  or put the reply in a file: {answer}",
        keyed_call_line(&div["expected"]),
        keyed_call_line(&div["actual"]),
    )
}

fn keyed_call_line(value: &Value) -> String {
    if value.is_null() {
        return "(no unused call of this protocol)".to_owned();
    }
    let key = value["key"].as_str().unwrap_or("?");
    match serde_json::from_value::<Call>(value["call"].clone()) {
        Ok(call) => format!("{key}  {}", call_line(&call)),
        Err(_) => key.to_owned(),
    }
}

/// A one-line description of a call, cut to a readable width.
#[must_use]
pub fn call_line(call: &Call) -> String {
    let text = match call {
        Call::Http { method, url, .. } => format!("{method} {url}"),
        Call::Postgres { steps } => {
            // Parse, Bind, and Execute of one statement are steps with the same SQL.
            let mut sql: Vec<_> = steps.iter().map(|s| collapse_sql(&s.sql)).collect();
            sql.dedup();
            sql.join("; ")
        }
        Call::Redis { args } => args.iter().map(arg_text).collect::<Vec<_>>().join(" "),
        Call::Mysql { sql, .. } | Call::Mssql { sql, .. } => collapse_sql(sql),
        Call::Mongo { db, command, .. } => format!("{db}.{command}"),
        Call::Nats { subject, request, .. } => {
            format!("{} {subject}", if *request { "request" } else { "publish" })
        }
        Call::Amqp { exchange, routing_key, .. } => format!("publish {exchange}/{routing_key}"),
        Call::Kafka { records } => {
            let mut topics: Vec<&str> = records.iter().map(|r| r.topic.as_str()).collect();
            topics.dedup();
            format!("produce {}", topics.join(","))
        }
    };
    cut(&text, MAX_CALL_CHARS)
}

fn arg_text(body: &Body) -> String {
    body.as_text().map_or_else(|| format!("<{} bytes>", body.len()), str::to_owned)
}

pub(crate) fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

/// One row of `reproit list`.
#[derive(Debug, Serialize)]
pub struct BugRow {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub recorded_at_ms: u64,
    pub method: String,
    pub target: String,
    pub status: u16,
    pub capture_status: CaptureStatus,
    pub kind: Kind,
    pub error: Option<ErrorIdentity>,
    pub kept: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// The name of the kept trace that the capture belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_name: Option<String>,
}

impl From<&Capture> for BugRow {
    fn from(c: &Capture) -> Self {
        Self {
            id: c.id.to_string(),
            name: c.name.clone(),
            recorded_at_ms: c.recorded_at_ms,
            method: c.request.method.clone(),
            target: c.request.target.clone(),
            status: c.outcome.status,
            capture_status: c.status,
            kind: c.kind,
            error: c.outcome.shown_error(),
            kept: false,
            trace_id: c.trace_id.as_ref().map(ToString::to_string),
            trace_name: None,
        }
    }
}

#[must_use]
pub fn bug_line(row: &BugRow) -> String {
    let error = row.error.as_ref().map_or("-".to_owned(), |e| format!("{}: {}", e.kind, e.message));
    let trace = row
        .trace_id
        .as_ref()
        .map_or(String::new(), |t| format!("  trace {}", label(row.trace_name.as_deref(), t)));
    let line = format!(
        "{} {}{}  {} {}  {}  {}{trace}",
        row.kind.tag(),
        label(row.name.as_deref(), &row.id),
        if row.kept { "  kept" } else { "" },
        row.method,
        cut(&row.target, 60),
        row.status,
        cut(&error, MAX_CALL_CHARS)
    );
    // One capture is one row: a line break in its text would forge another one.
    printable(&line).replace('\n', "\\n")
}

/// The warning for failed requests dropped as ambiguous, or `None` when there are none.
#[must_use]
pub fn warning(stats: &RecordStats) -> Option<String> {
    let name = |p| serde_json::to_value(p).ok()?.as_str().map(str::to_owned);
    let names: Vec<String> = stats.ambiguous_by_protocol.keys().filter_map(name).collect();
    let traffic = match names.as_slice() {
        [rest @ .., last] if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => names.concat(),
    };
    let dropped = stats.dropped_ambiguous;
    (dropped > 0).then(|| {
        format!(
            "WARNING: {dropped} failed requests were dropped: untagged concurrent {traffic} \
             traffic made them ambiguous. Use instrumentPg(pg) or instrumentRedis(Redis) in \
             Node, PgConnection, Psycopg2Connection, or instrument_redis() in Python, \
             reproit::tag_sql or hold_sql in Rust, ReproitCommandInterceptor (EF Core), ReproitHandler (HttpClient), or Reproit.TagSql in .NET, reproit.Open or reproit.TagSQL in Go, \
             ReproitDataSource in Java. For StackExchange.Redis use AddReproitLease. \
             See docs/sdks.md#attribution."
        )
    })
}

/// The warning for repeated failures that `[record] cooldown_secs` held back.
#[must_use]
pub fn suppressed(stats: &RecordStats, cooldown_secs: u64) -> Option<String> {
    let n = stats.suppressed_duplicates;
    let why = format!("matched a capture from the last {cooldown_secs} s ([record] cooldown_secs)");
    (n > 0).then(|| format!("WARNING: {n} repeated failures were not captured: they {why}"))
}
