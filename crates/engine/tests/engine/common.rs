use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use reproit_record::{
    Body, Call, Capture, CaptureId, CaptureStatus, Effect, FORMAT, HttpRequest, OpId, Outcome,
    PgStep, Reply, Ticks,
};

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
    let reply = Reply::Http { status: 200, headers: pairs(headers), body };
    Effect::new(http_call(url, headers, ""), reply)
}

pub fn pg(sql: &str, param: &str) -> Effect {
    let step = PgStep {
        sql: sql.to_owned(),
        params: vec![Some(Body::Text(param.to_owned()))],
        execute: true,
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
