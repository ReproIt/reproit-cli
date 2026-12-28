//! `reproit create <spec.json|->`: an authored capture. Replay runs the spec offline against the
//! app first, and only a spec that reproduces a failure with no upstream socket is sealed. A
//! sealed authored capture is a normal capture with `origin = "authored"`: it replays, keeps,
//! and checks like a recorded one.

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail, ensure};
use reproit_engine::{now_ms, os_random};
use reproit_record::{
    Answer, Body, CallKey, Capture, CaptureId, CaptureStatus, FORMAT, HttpRequest, Kind, Limits,
    OpId, Origin, Outcome, Protocol, Ticks, clean_name,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::commands::{self, Done};
use crate::output;
use crate::project::Project;
use crate::replay::{self, Report, Verdict};

/// The spec. `calls` maps call keys to replies in the `--answer` file shapes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub request: SpecRequest,
    /// The claims that the verify-auth hook returns: one object, or a list in read order.
    pub auth_claims: Option<Value>,
    /// Unix time in milliseconds that the app reads: one number, or a list in read order.
    pub clock: Option<Value>,
    #[serde(default)]
    pub env: BTreeMap<String, Option<String>>,
    pub service: Option<String>,
    #[serde(default)]
    pub calls: BTreeMap<String, Value>,
    pub expect_failure: Option<Expect>,
    /// A display name for the capture.
    pub name: Option<String>,
    /// A success check: a happy path that must answer 2xx with no failed assert.
    #[serde(default)]
    pub success: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecRequest {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// A string goes as it is. Other JSON goes as JSON text.
    #[serde(default)]
    pub body: Value,
}

/// The failure to reproduce. Without it: a status of 500 or more, or an unhandled exception.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    pub status: Option<u16>,
    pub error_kind: Option<String>,
}

/// The capture that `spec` describes, with a placeholder outcome until replay gives the real one.
///
/// # Errors
/// The spec has a bad call key, an answer of the wrong shape, or a value out of range.
pub fn build(spec: &Spec, id: CaptureId, now_ms: u64, service: Option<String>) -> Result<Capture> {
    let mut answers = BTreeMap::new();
    for (key, value) in &spec.calls {
        let key = CallKey::try_from(key.clone()).map_err(|_| {
            anyhow!("calls: {key:?} is not a call key (<protocol>:<verb>:<12 hex>)")
        })?;
        Answer::parse(key.protocol(), value).with_context(|| format!("calls[{key:?}]"))?;
        answers.insert(key, value.clone());
    }
    let clock = one_or_list(spec.clock.as_ref())
        .into_iter()
        .map(|v| v.as_f64().ok_or_else(|| anyhow!("clock: {v} is not a number")))
        .collect::<Result<_>>()?;
    let req = &spec.request;
    let body = match &req.body {
        Value::Null => Body::default(),
        Value::String(text) => Body::Text(text.clone()),
        other => Body::Text(other.to_string()),
    };
    let capture = Capture {
        format: FORMAT,
        op_id: OpId::try_from(id.to_string())?,
        id,
        recorded_at_ms: now_ms,
        status: CaptureStatus::Failed,
        request: HttpRequest {
            method: req.method.to_ascii_uppercase(),
            target: req.path.clone(),
            headers: req.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            body,
        },
        job: None,
        outcome: Outcome::new(500, None),
        effects: Vec::new(),
        boot: Vec::new(),
        support: Vec::new(),
        ticks: Ticks {
            clock,
            env: spec.env.clone(),
            auth: one_or_list(spec.auth_claims.as_ref()),
            ..Ticks::default()
        },
        trace_id: None,
        parent_op_id: None,
        service: spec.service.clone().or(service),
        origin: Origin::Authored,
        kind: if spec.success { Kind::Success } else { Kind::Failure },
        answers,
        name: None,
        backend_env: None,
        timezone: crate::timezone::host(),
        python_hash_seed: None,
        kept_secrets: BTreeMap::new(),
    };
    capture.validate(Limits::DEFAULT).context("invalid spec")?;
    Ok(capture)
}

fn one_or_list(value: Option<&Value>) -> Vec<Value> {
    match value {
        None => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(one) => vec![one.clone()],
    }
}

/// Replays the spec, then seals it into the sink only when the failure reproduces offline, or
/// for a success spec, when the app answers 2xx with no failed assert.
///
/// # Errors
/// The spec is not valid, the app does not start, the failure does not reproduce, or the sink
/// write fails.
pub async fn create(
    project: &Project,
    spec: &Value,
    name: Option<String>,
    success: bool,
) -> Result<Done> {
    let mut spec: Spec = serde_json::from_value(spec.clone()).context("invalid spec")?;
    spec.success |= success;
    if spec.success && spec.expect_failure.is_some() {
        bail!("a success spec cannot have expect_failure");
    }
    let name = name.or(spec.name.clone()).map(|n| clean_name(&n)).transpose()?.flatten();
    let now = now_ms();
    let mut random = [0u8; 4];
    os_random(&mut random);
    let id = CaptureId::new(now, u32::from_le_bytes(random));
    let service = project.config.service_name(&project.root);
    let mut capture = build(&spec, id, now, service)?;
    capture.name = name;
    let mut report = replay::replay(project, capture.clone(), BTreeMap::new(), false).await?;
    // The outcome of `capture` is still a placeholder, so there is no failure to compare with.
    (report.different_failure, report.warning) = (None, None);
    let got = output::outcome_summary(report.status, report.error.as_ref());
    if report.result == Verdict::Diverged {
        return Ok(diverged(&report));
    }
    let sockets = report.upstream_sockets;
    ensure!(sockets == 0, "replay opened {sockets} upstream sockets, so the spec is not offline");
    match report.result {
        Verdict::StillFails | Verdict::Pass => {}
        Verdict::Regression => bail!("success capsule did not pass: the app gave {got}"),
        Verdict::Fixed | Verdict::NotCalled | Verdict::Diverged => {
            bail!("authored capsule did not reproduce a failure (the app gave {got})")
        }
    }
    if report.guessed_unbound > 0 && report.result == Verdict::StillFails {
        bail!(
            "authored capsule did not reproduce a failure that replay can trust: the app prepared \
             a Postgres statement whose parameter types it did not declare, replay guessed text, \
             and the app never ran the statement, so {got} can come from the guess (for example \
             asyncpg `expected str, got UUID`)"
        );
    }
    if let Some(expect) = &spec.expect_failure {
        let kind = report.error.as_ref().map(|e| e.kind.as_str());
        if expect.status.is_some_and(|s| report.status != Some(s))
            || expect.error_kind.as_deref().is_some_and(|k| kind != Some(k))
        {
            bail!(
                "authored capsule did not reproduce a failure: expect_failure does not match {got}"
            );
        }
    }
    capture.outcome = Outcome::new(report.status.unwrap_or(500), report.error.clone());
    // Only the outcome loses the secrets of the spec: it goes to Cloud in clear, the rest sealed.
    let mut redacted = capture.clone();
    project.redactor().redact(&mut redacted);
    capture.outcome = redacted.outcome;
    let id = capture.id.clone();
    project.store.save(&capture).await.map_err(|err| anyhow!("cannot save {id}: {err}"))?;
    let shown = commands::tagged(capture.kind, capture.name.as_deref(), &id);
    let text = if spec.success {
        format!("created {shown} (authored): replay passes with {got}\nreproit keep {id}")
    } else {
        format!("created {shown} (authored): replay still fails with {got}\nreproit {id}")
    };
    let json = json!({"result": "created", "id": id, "name": capture.name, "origin": "authored",
        "kind": capture.kind, "replay": report});
    Ok(Done { json, text, code: 0 })
}

/// The call that the spec does not answer, and a reply to fill in.
fn diverged(report: &Report) -> Done {
    let actual = report.diverged.as_ref().map_or(&Value::Null, |d| &d["actual"]);
    let key = actual["key"].as_str().unwrap_or_default();
    let snippet = CallKey::try_from(key.to_owned()).map_or(Value::Null, |k| snippet(&k, actual));
    let hint = report.diverged.as_ref().map_or(&Value::Null, |d| &d["hint"]);
    let hint_line = hint.as_str().map_or(String::new(), |hint| format!("\n  hint: {hint}"));
    let text = format!(
        "diverged: the app made a call that the spec does not answer\n  call: {}{hint_line}\nAdd this to \
         \"calls\" in the spec, fill in the reply, and run reproit create again:\n  {}: {snippet}",
        serde_json::from_value(actual["call"].clone())
            .map_or_else(|_| actual["call"].to_string(), |call| output::call_line(&call)),
        Value::from(key),
    );
    let mut json = json!({"result": "diverged", "call_key": key, "call": actual["call"],
        "snippet": {key: snippet}});
    if !hint.is_null() {
        json["hint"] = hint.clone();
    }
    Done { json, text, code: Verdict::Diverged.exit_code() }
}

/// A Redis reply of the type that the command returns: the client library checks the type.
fn redis_snippet(verb: &str) -> Value {
    const INTEGER: &str = "incr incrby decr decrby del unlink exists expire pexpire expireat \
        pexpireat ttl pttl persist touch llen lpush rpush linsert lrem sadd srem scard sismember \
        hset hsetnx hdel hlen hexists hincrby hstrlen zadd zrem zcard zcount setnx append strlen \
        setrange publish pfadd pfcount bitcount dbsize";
    const ARRAY: &str = "mget hmget hgetall hkeys hvals lrange smembers sinter sunion sdiff \
        zrange zrangebyscore zrevrange keys scan hscan sscan";
    const BULK: &str = "get hget getset getdel lpop rpop lindex spop incrbyfloat";
    let is = |list: &str| list.split_whitespace().any(|word| word == verb);
    match () {
        () if is(INTEGER) => json!(1),
        () if is(ARRAY) => json!([]),
        () if is(BULK) => json!("value"),
        () => json!({"status": "OK"}),
    }
}

/// A reply in the answer shape of the call's protocol, to edit.
#[must_use]
pub fn snippet(key: &CallKey, actual: &Value) -> Value {
    let verb = key.as_str().split(':').nth(1).unwrap_or_default();
    match (key.protocol(), verb) {
        (Protocol::Http, _) => {
            json!({"status": 200, "headers": {"content-type": "application/json"}, "body": {}})
        }
        (Protocol::Postgres | Protocol::Mysql, "select") => {
            json!({"columns": ["id"], "rows": [[1]]})
        }
        (Protocol::Postgres, "insert") => {
            json!({"columns": [], "rows": [], "command": "INSERT 0 1"})
        }
        (Protocol::Postgres, _) => {
            json!({"columns": [], "rows": [], "command": format!("{} 1", verb.to_uppercase())})
        }
        (Protocol::Mysql, "prepare") => {
            let sql = actual["call"]["mysql"]["sql"].as_str().unwrap_or_default();
            json!({"params": sql.matches('?').count()})
        }
        (Protocol::Mysql, _) => json!({"affected_rows": 1, "last_insert_id": 0}),
        (Protocol::Mssql, "select") => json!({"columns": ["id"], "rows": [[1]]}),
        (Protocol::Mssql, _) => json!({"affected_rows": 1}),
        (Protocol::Redis, verb) => redis_snippet(verb),
        (Protocol::Mongo, "find" | "aggregate") => {
            let db = actual["call"]["mongo"]["db"].as_str().unwrap_or("db");
            json!({"cursor": {"id": {"$numberLong": "0"}, "ns": format!("{db}.collection"),
                "firstBatch": []}})
        }
        (Protocol::Mongo, _) => json!({"ok": 1, "n": 1}),
        (Protocol::Nats | Protocol::Amqp | Protocol::Kafka, _) => json!({"ack": true}),
    }
}

/// Reads a spec from a file, or from stdin for `-`.
///
/// # Errors
/// The file cannot be read or is not JSON.
pub fn read_spec(path: &str) -> Result<Value> {
    let text = if path == "-" {
        std::io::read_to_string(std::io::stdin()).context("cannot read the spec from stdin")?
    } else {
        std::fs::read_to_string(path).with_context(|| format!("cannot read {path}"))?
    };
    serde_json::from_str(&text).with_context(|| format!("{path} is not JSON"))
}
