use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use reproit_engine::{Cipher, Control, Recorder, Redactor, Sink, Store};
use reproit_record::{
    Body, Call, Capture, CaptureId, CaptureStatus, Effect, FORMAT, HttpRequest, Limits, OpId,
    Outcome, PgStep, Reply, Ticks, TraceLink,
};

/// Free-text secrets of each class. The canaries carry no real key shape.
pub const SECRETS: [&str; 7] = [
    "sk_test_CANARYAAAA1111",
    "rk_live_CANARYBBBB2222",
    "sk-CANARYCCCC3333",
    "Cookie: session=CANARYDDDD4444",
    "password=CANARYEEEE5555",
    "REPROIT_KEY=CANARYFFFF6666",
    "token=CANARYGGGG7777",
];

pub fn op(id: &str) -> OpId {
    OpId::try_from(id.to_owned()).unwrap()
}

pub fn redis_call(args: &[&str]) -> Call {
    Call::Redis { args: args.iter().map(|a| Body::Text((*a).to_owned())).collect() }
}

pub fn redis(args: &[&str], reply: &str) -> Effect {
    Effect::new(redis_call(args), Reply::Redis { wire: Body::Text(reply.to_owned()) })
}

fn pairs(headers: &[(&str, &str)]) -> Vec<(String, String)> {
    headers.iter().map(|(n, v)| ((*n).to_owned(), (*v).to_owned())).collect()
}

pub fn http_call(url: &str, headers: &[(&str, &str)], body: &str) -> Call {
    let (method, url, body) = ("POST".to_owned(), url.to_owned(), Body::Text(body.to_owned()));
    Call::Http { method, url, headers: pairs(headers), body }
}

pub fn http(url: &str, headers: &[(&str, &str)], reply_body: &str) -> Effect {
    let body = Body::Text(reply_body.to_owned());
    let reply = Reply::Http { status: 200, headers: pairs(headers), body, trailers: vec![] };
    Effect::new(http_call(url, headers, ""), reply)
}

pub fn pg(sql: &str, param: &str) -> Effect {
    let step = PgStep {
        sql: sql.to_owned(),
        params: vec![Some(Body::Text(param.to_owned()))],
        execute: true,
        ..PgStep::default()
    };
    Effect::new(
        Call::Postgres { steps: vec![step] },
        Reply::Postgres { wire: Body::Text("Z".to_owned()) },
    )
}

pub fn request() -> HttpRequest {
    HttpRequest {
        method: "GET".to_owned(),
        target: "/orders/1".to_owned(),
        headers: vec![("host".to_owned(), "app".to_owned())],
        body: Body::default(),
    }
}

/// A request like [`request`], to `target`.
pub fn request_to(target: &str) -> HttpRequest {
    HttpRequest { target: target.to_owned(), ..request() }
}

/// Ends op `id` with `status` and an optional `captureNow` reason.
pub fn fail(recorder: &Recorder, id: &str, status: u16, reason: Option<&str>) {
    recorder.start(op(id), request(), TraceLink::default());
    let mut end = outcome(status);
    end.capture_reason = reason.map(str::to_owned);
    recorder.end(op(id), end, Ticks::default());
}

/// A store over a fresh local folder, with a new key.
pub fn local_store(tag: &str) -> Arc<Store> {
    Arc::new(Store::new(Sink::Local { dir: temp_dir(tag) }, Cipher::generate()))
}

/// A recorder over `store` with default limits and redaction.
pub fn recorder_over(store: &Arc<Store>) -> Arc<Recorder> {
    Recorder::new(Arc::clone(store), Redactor::new(&[], &[]), Limits::DEFAULT)
}

/// A recorder over a fresh local store.
pub fn recorder() -> Arc<Recorder> {
    recorder_over(&local_store("rec"))
}

pub fn outcome(status: u16) -> Outcome {
    Outcome::new(status, None)
}

pub fn capture(effects: Vec<Effect>, boot: Vec<Effect>, support: Vec<Effect>) -> Capture {
    Capture {
        format: FORMAT,
        id: CaptureId::new(1_797_166_492_921, 0x18bb_0d50),
        recorded_at_ms: 1_797_166_492_921,
        op_id: op("op1"),
        status: CaptureStatus::Failed,
        request: request(),
        job: None,
        outcome: outcome(500),
        effects,
        boot,
        support,
        ticks: Ticks {
            clock: vec![1_765_800_000_000.5],
            rand: vec![0.25],
            values: [("flags".to_owned(), vec![serde_json::json!({"beta": true})])].into(),
            ..Ticks::default()
        },
        trace_id: None,
        parent_op_id: None,
        service: None,
        origin: reproit_record::Origin::Recorded,
        kind: reproit_record::Kind::Failure,
        answers: std::collections::BTreeMap::new(),
        name: None,
        backend_env: None,
        timezone: None,
        python_hash_seed: None,
        kept_secrets: std::collections::BTreeMap::new(),
    }
}

/// A fresh directory under the system temp dir, unique per process and call.
pub fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("reproit-engine-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}
