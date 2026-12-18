//! Unit tests: the shim against an in-test fake control server that speaks the NDJSON protocol.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use axum::body::{Body, to_bytes};
use axum::extract::Query;
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use reproit::{Mode, OutboundLayer, ReproitLayer};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tower::{Layer, ServiceExt, service_fn};

type Frames = Arc<Mutex<Vec<Value>>>;

/// Listens on loopback, keeps every frame, answers hello itself and the rest with `reply`.
async fn fake(reply: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static) -> (String, Frames) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (frames, reply) = (Frames::default(), Arc::new(reply));
    let seen = frames.clone();
    tokio::spawn(async move {
        loop {
            let (rd, mut wr) = listener.accept().await.unwrap().0.into_split();
            let (seen, reply) = (seen.clone(), reply.clone());
            tokio::spawn(async move {
                let mut lines = BufReader::new(rd).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    seen.lock().unwrap().push(frame.clone());
                    let hello = (frame["t"] == "hello").then(|| json!({"t": "hello"}));
                    if let Some(mut out) = hello.or_else(|| reply(&frame)) {
                        if out.is_object() {
                            out["id"] = frame["id"].clone();
                        }
                        wr.write_all(format!("{out}\n").as_bytes()).await.unwrap();
                    }
                }
            });
        }
    });
    (addr, frames)
}

fn record_ok(frame: &Value) -> Option<Value> {
    (frame["t"] != "hello").then(|| json!({"t": "ok"}))
}

/// The header an outbound request carries after the layer, empty when it adds none.
async fn outbound() -> String {
    let echo = |req: Request<()>| async move {
        let sent = req.headers().get("x-reproit-op").map_or("", |v| v.to_str().unwrap());
        Ok::<_, std::convert::Infallible>(sent.to_owned())
    };
    OutboundLayer.layer(service_fn(echo)).oneshot(Request::new(())).await.unwrap()
}

async fn ticks_route() -> Json<Value> {
    let ms = || reproit::time::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() * 1000.0;
    Json(json!({
        "clock": [ms(), ms()], "rand": [reproit::rand::f64(), reproit::rand::f64()],
        "uuid": [reproit::uuid::new_v4(), reproit::uuid::new_v4()],
        "path": reproit::env("PATH"), "shell": reproit::env("SHELL"),
        "outbound": outbound().await, "sql": reproit::tag_sql("S"), "header": reproit::op_header().map(|h| h.1),
    }))
}

async fn slow(Query(q): Query<Vec<(String, u64)>>) -> String {
    tokio::time::sleep(Duration::from_millis(q[0].1)).await;
    reproit::tag_sql("S")
}

fn app(addr: &str, mode: Mode) -> Router {
    Router::new()
        .route("/echo", post(|body: Body| async move { body }))
        .route("/boom", get(|| async { panic!("boom") }))
        .route("/five", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
        .route("/ticks", get(ticks_route))
        .route("/slow", get(slow))
        .route("/auth", get(|| async { auth(Ok(json!({"sub": "u1"}))) }))
        .route("/deny", get(|| async { auth(Err("bad".to_owned())) }))
        .route(
            "/thrice",
            get(|| async {
                [auth(Err("x".into())), auth(Err("x".into())), auth(Err("x".into()))].join(" ")
            }),
        )
        .route("/charge", get(|| async { reproit::capture_now(&"x".repeat(1200)) }))
        .route("/holds", get(|| async { reproit::assert(true, "holds") }))
        .route("/fails", get(|| async { reproit::assert(false, "negative balance") }))
        .route("/never", get(|| async { reproit::unreachable("unknown state") }))
        .route("/values", get(values_route))
        .layer(ReproitLayer::new(addr, mode))
}

async fn call(app: &Router, req: Request<Body>) -> (StatusCode, Vec<u8>) {
    let resp = app.clone().oneshot(req).await.unwrap();
    (resp.status(), to_bytes(resp.into_body(), 8 << 20).await.unwrap().to_vec())
}

fn get_req(target: &str, op: Option<&str>) -> Request<Body> {
    let op = op.unwrap_or("none");
    Request::get(target).header("x-reproit-op", op).body(Body::empty()).unwrap()
}

/// The `end` frame arrives after the response, so wait for it.
async fn frames_of(frames: &Frames, kind: &str, want: usize) -> Vec<Value> {
    for _ in 0..200 {
        let all = frames.lock().unwrap().clone();
        let found: Vec<Value> = all.into_iter().filter(|f| f["t"] == kind).collect();
        if found.len() >= want {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {kind} frame");
}

async fn json_call(app: &Router, req: Request<Body>) -> Value {
    serde_json::from_slice(&call(app, req).await.1).unwrap()
}

#[tokio::test]
async fn record_sends_hello_start_end_and_keeps_the_body() {
    let (addr, frames) = fake(record_ok).await;
    let req = Request::post("/echo?a=1").header("x-k", "v").body(Body::from("hi")).unwrap();
    let router = app(&addr, Mode::Record);
    assert_eq!(call(&router, req).await, (StatusCode::OK, b"hi".to_vec()));
    let (start, end) = (frames_of(&frames, "start", 1).await, frames_of(&frames, "end", 1).await);
    assert_eq!(frames_of(&frames, "hello", 1).await[0]["sdk"], "rust");
    let op = start[0]["op"].as_str().unwrap();
    assert!(op.len() == 16 && op.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    let req = &start[0]["req"];
    assert_eq!((&req["method"], &req["target"]), (&json!("POST"), &json!("/echo?a=1")));
    assert_eq!(req["body"], json!({"text": "hi"}));
    assert!(req["headers"].as_array().unwrap().contains(&json!(["x-k", "v"])));
    assert_eq!(
        (&end[0]["op"], &end[0]["outcome"]),
        (&start[0]["op"], &json!({"status": 200, "error": null}))
    );
    // A chunked body past 4 MiB reaches the app whole and is not recorded.
    let chunk = futures::stream::iter((0..5).map(|_| Ok::<_, std::io::Error>(vec![b'x'; 1 << 20])));
    let big = Request::post("/echo").body(Body::from_stream(chunk)).unwrap();
    assert_eq!(call(&router, big).await.1.len(), 5 << 20);
    assert_eq!(frames_of(&frames, "start", 1).await.len(), 1, "only the small request started");
    // A panic is a 500 with its identity, and a 5xx response alone is a failure.
    assert_eq!(call(&router, get_req("/boom", None)).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(call(&router, get_req("/five", None)).await.0, StatusCode::SERVICE_UNAVAILABLE);
    let ends = frames_of(&frames, "end", 3).await;
    let error = &ends[1]["outcome"]["error"];
    assert_eq!((&error["kind"], &error["message"]), (&json!("panic"), &json!("boom")));
    let frame = error["frame"].as_str().unwrap();
    assert!(!frame.starts_with('/') && frame.contains("tests/layer.rs:"), "{frame}");
    assert_eq!(ends[2]["outcome"], json!({"status": 503, "error": null}));
}

#[tokio::test]
async fn record_keeps_ticks_and_tags_inside_the_op() {
    let (addr, frames) = fake(record_ok).await;
    let got = json_call(&app(&addr, Mode::Record), get_req("/ticks", None)).await;
    let op = frames_of(&frames, "start", 1).await[0]["op"].as_str().unwrap().to_owned();
    assert_eq!((&got["sql"], &got["header"]), (&json!(format!("/*reproit:{op}*/ S")), &json!(op)));
    assert_eq!(got["outbound"], op, "the outbound layer adds the op header");
    let ticks = frames_of(&frames, "end", 1).await[0]["ticks"].clone();
    for lane in ["clock", "rand", "uuid"] {
        assert_eq!(ticks[lane], got[lane], "{lane}");
    }
    assert_eq!((&ticks["env"]["PATH"], &ticks["env"]["SHELL"]), (&got["path"], &got["shell"]));
}

fn replay_with(ticks: Value) -> impl Fn(&Value) -> Option<Value> {
    move |f| match f["t"].as_str() {
        Some("start") => Some(json!({"t": "ticks", "ticks": ticks})),
        _ => Some(json!({"t": "ok"})),
    }
}

#[tokio::test]
async fn replay_serves_ticks_in_order_then_falls_back() {
    let uuid = "11111111-2222-4333-8444-555555555555";
    let recorded = json!({"clock": [1_700_000_000_000.5], "rand": [0.25], "uuid": [uuid],
                          "env": {"PATH": "/x"}});
    let (addr, frames) = fake(replay_with(recorded)).await;
    let router = app(&addr, Mode::Replay);
    let first = json_call(&router, get_req("/ticks", Some("op-1"))).await;
    assert_eq!(first["clock"], json!([1_700_000_000_000.5, 1_700_000_000_000.5]));
    assert_eq!((&first["rand"][0], &first["uuid"][0]), (&json!(0.25), &json!(uuid)));
    assert_eq!((&first["path"], &first["header"]), (&json!("/x"), &json!("op-1")));
    let shell = std::env::var("SHELL").ok().map_or(Value::Null, Value::String);
    assert_eq!(first["shell"], shell, "an unrecorded env name reads the real variable");
    // Past the end, rand and uuid come from a PRNG seeded with the op ID.
    let again = json_call(&router, get_req("/ticks", Some("op-1"))).await;
    let other = json_call(&router, get_req("/ticks", Some("op-2"))).await;
    assert_eq!((&first["rand"][1], &first["uuid"][1]), (&again["rand"][1], &again["uuid"][1]));
    assert_ne!(first["rand"][1], other["rand"][1]);
    let spent = first["uuid"][1].as_str().unwrap();
    assert!(spent.len() == 36 && &spent[14..15] == "4" && "89ab".contains(&spent[19..20]));
    let end = frames_of(&frames, "end", 1).await;
    assert_eq!((&end[0]["op"], &end[0]["ticks"]["clock"]), (&json!("op-1"), &json!([])));
}

#[tokio::test]
async fn replay_without_ticks_fails_closed() {
    let (addr, _) = fake(|f| (f["t"] == "start").then(|| json!({"t": "error"}))).await;
    let status = call(&app(&addr, Mode::Replay), get_req("/ticks", Some("op-9"))).await.0;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn fails_open_without_a_server_and_on_garbage_replies() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().to_string();
    let (garbage, _) = fake(|_| Some(json!("garbage"))).await;
    for addr in [closed, garbage] {
        let req = Request::post("/echo").body(Body::from("a")).unwrap();
        assert_eq!(call(&app(&addr, Mode::Record), req).await, (StatusCode::OK, b"a".to_vec()));
    }
}

#[tokio::test]
async fn concurrent_ops_keep_separate_contexts() {
    let (addr, frames) = fake(record_ok).await;
    let router = app(&addr, Mode::Record);
    let slow_call = |n: u32| call(&router, get_req(&format!("/slow?n={n}"), None));
    let (a, b) = tokio::join!(slow_call(80), slow_call(5));
    let starts = frames_of(&frames, "start", 2).await;
    for (target, (_, body)) in [("/slow?n=80", a), ("/slow?n=5", b)] {
        let start = starts.iter().find(|s| s["req"]["target"] == target).unwrap();
        assert_eq!(
            String::from_utf8(body).unwrap(),
            format!("/*reproit:{}*/ S", start["op"].as_str().unwrap())
        );
    }
}

#[tokio::test]
async fn outside_an_op_the_real_sources_run_untouched() {
    assert_eq!((reproit::tag_sql("SELECT 1"), reproit::op_header()), ("SELECT 1".into(), None));
    assert_eq!(outbound().await, "");
    assert_eq!(reproit::env("PATH"), std::env::var("PATH").ok());
    assert!(reproit::time::now().elapsed().unwrap() < Duration::from_secs(1));
    assert_ne!(reproit::uuid::new_v4(), reproit::uuid::new_v4());
    assert!((0.0..1.0).contains(&reproit::rand::f64()));
    if std::env::var_os("REPROIT_CONTROL").is_none() {
        let router =
            Router::new().route("/ticks", get(ticks_route)).layer(ReproitLayer::from_env());
        assert_eq!(json_call(&router, get_req("/ticks", None)).await["sql"], "S");
    }
}

fn is_hex(id: &Value, len: usize) -> bool {
    id.as_str().is_some_and(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[tokio::test]
async fn inbound_trace_headers_and_capture_now_reach_the_engine() {
    let (addr, frames) = fake(record_ok).await;
    let router = app(&addr, Mode::Record);
    let charge = |trace: &str, parent: &str| {
        let req = Request::get("/charge").header("x-reproit-trace", trace);
        req.header("x-reproit-parent", parent).body(Body::empty()).unwrap()
    };
    assert_eq!(call(&router, charge("t-1", "p_2")).await.0, StatusCode::OK);
    call(&router, charge("bad trace", &"p".repeat(65))).await;
    let starts = frames_of(&frames, "start", 2).await;
    assert_eq!((&starts[0]["trace"], &starts[0]["parent"]), (&json!("t-1"), &json!("p_2")));
    assert!(is_hex(&starts[1]["trace"], 32) && starts[1].get("parent").is_none());
    let outcome = &frames_of(&frames, "end", 2).await[0]["outcome"];
    assert_eq!(
        (&outcome["status"], &outcome["capture_reason"]),
        (&json!(200), &json!("x".repeat(1000)))
    );
}

#[tokio::test]
async fn assert_and_unreachable_set_capture_reason_only_on_failure() {
    reproit::assert(false, "outside an op does nothing");
    reproit::unreachable("outside an op does nothing");
    let (addr, frames) = fake(record_ok).await;
    let router = app(&addr, Mode::Record);
    for target in ["/holds", "/fails", "/never"] {
        assert_eq!(call(&router, get_req(target, None)).await.0, StatusCode::OK);
    }
    let ends = frames_of(&frames, "end", 3).await;
    let reasons: Vec<&Value> = ends.iter().map(|e| &e["outcome"]["capture_reason"]).collect();
    assert_eq!(reasons, [&Value::Null, &json!("negative balance"), &json!("unknown state")]);
}

/// Runs one `child_*` test in a new process, so the env that `run_op` reads once is fresh.
async fn child(test: &str, addr: &str, envs: &[(&str, &str)]) {
    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test]).env("REPROIT_TEST_CHILD", "1").env("REPROIT_CONTROL", addr);
    let out = cmd.envs(envs.iter().copied()).output().await.unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
}

fn in_child() -> bool {
    std::env::var_os("REPROIT_TEST_CHILD").is_some()
}

#[tokio::test]
async fn run_op_records_jobs_with_trace_parent_and_reason() {
    let (addr, frames) = fake(record_ok).await;
    let hosts =
        [("REPROIT_MODE", "record"), ("REPROIT_INTERNAL_HOSTS", "api.internal, [::1]:8001")];
    child("child_job_record", &addr, &hosts).await;
    let starts = frames_of(&frames, "start", 3).await;
    let (mail, nested, fail) = (&starts[0], &starts[1], &starts[2]);
    assert_eq!(
        mail["req"],
        json!({"method": "JOB", "target": "/mail", "headers": [],
                                   "body": {"text": "{\"to\":\"a\"}"}})
    );
    assert!(is_hex(&mail["op"], 16) && is_hex(&mail["trace"], 32) && mail.get("parent").is_none());
    assert_eq!((&nested["trace"], &nested["parent"]), (&mail["trace"], &mail["op"]));
    let ends = frames_of(&frames, "end", 3).await;
    let end = |s: &Value| ends.iter().find(|e| e["op"] == s["op"]).unwrap()["outcome"].clone();
    assert_eq!(end(mail), json!({"status": 200, "error": null, "capture_reason": "wrong total"}));
    let (fail, kind) = (end(fail), std::any::type_name::<std::io::Error>());
    let error = json!({"kind": kind, "message": "nope", "frame": null});
    assert_eq!(fail, json!({"status": 500, "error": error}));
}

#[tokio::test]
async fn child_job_record() {
    if !in_child() {
        return;
    }
    let names = |uri: &str| -> Vec<&str> {
        reproit::outbound_headers(&uri.parse().unwrap()).into_iter().map(|h| h.0).collect()
    };
    let out = reproit::run_op("mail", json!({"to": "a"}), |p| async move {
        reproit::capture_now("wrong total");
        reproit::capture_now("second");
        let all = ["x-reproit-op", "x-reproit-trace", "x-reproit-parent"];
        assert_eq!(names("http://API.internal:9/x"), all);
        assert_eq!(names("http://[::1]:8001/"), all);
        assert_eq!(names("http://[::1]/"), ["x-reproit-op"]);
        assert_eq!(names("https://other.example/"), ["x-reproit-op"]);
        let nested = reproit::run_op("nested", 1, |n| async move { Ok::<_, Infallible>(n) });
        assert_eq!(nested.await, Ok(1));
        Ok::<_, std::io::Error>(p["to"].clone())
    });
    assert_eq!(out.await.unwrap(), "a");
    let fail =
        reproit::run_op("fail", (), |()| async { Err::<(), _>(std::io::Error::other("nope")) });
    assert_eq!(fail.await.unwrap_err().to_string(), "nope");
    assert_eq!(names("http://api.internal/"), Vec::<&str>::new(), "outside an op");
}

#[tokio::test]
async fn run_op_replays_the_recorded_payload_once() {
    let ticks =
        json!({"t": "ticks", "ticks": {"rand": [0.5]}, "payload": {"text": "{\"to\":\"rec\"}"}});
    let (addr, frames) =
        fake(move |f| Some(if f["t"] == "start" { ticks.clone() } else { json!({"t": "ok"}) }))
            .await;
    let envs =
        [("REPROIT_MODE", "replay"), ("REPROIT_REPLAY_JOB", "mail"), ("REPROIT_REPLAY_OP", "op-7")];
    child("child_job_replay", &addr, &envs).await;
    let starts = frames_of(&frames, "start", 1).await;
    assert_eq!(
        (starts.len(), &starts[0]["op"], &starts[0]["req"]["target"]),
        (1, &json!("op-7"), &json!("/mail"))
    );
    assert_eq!(frames_of(&frames, "end", 1).await[0]["outcome"]["status"], 200);
}

#[tokio::test]
async fn child_job_replay() {
    if !in_child() {
        return;
    }
    let run = |name: &'static str| {
        reproit::run_op(name, json!({"to": "live"}), |p| async move {
            Ok::<_, Infallible>((p["to"].clone(), reproit::rand::f64()))
        })
    };
    assert_eq!(run("other").await.unwrap().0, "live", "another job runs without Repro It");
    assert_eq!(run("mail").await.unwrap(), (json!("rec"), 0.5));
    assert_eq!(run("mail").await.unwrap().0, "live", "only the first call replays");
}

fn auth(verdict: Result<Value, String>) -> String {
    format!("{:?}", reproit::verify_auth("secret-token", |_| verdict))
}

async fn text(app: &Router, path: &str, op: Option<&str>) -> String {
    String::from_utf8(call(app, get_req(path, op)).await.1).unwrap()
}

#[tokio::test]
async fn record_keeps_claims_but_not_the_token_and_a_failure_as_null() {
    let (addr, frames) = fake(record_ok).await;
    let router = app(&addr, Mode::Record);
    assert_eq!(text(&router, "/auth", None).await, r#"Ok(Object {"sub": String("u1")})"#);
    assert_eq!(text(&router, "/deny", None).await, r#"Err(Verify("bad"))"#);
    let ends = frames_of(&frames, "end", 2).await;
    assert_eq!(ends[0]["ticks"]["auth"], json!([{"sub": "u1"}]));
    assert_eq!(ends[1]["ticks"]["auth"], json!([null]));
    assert!(!frames.lock().unwrap().iter().any(|f| f.to_string().contains("secret-token")));
}

#[tokio::test]
async fn replay_serves_claims_without_verify_and_fails_closed() {
    let (addr, _) = fake(replay_with(json!({"auth": [{"sub": "u2"}, null]}))).await;
    let got = text(&app(&addr, Mode::Replay), "/thrice", Some("o")).await;
    let failed = r#"Err(Replay("the recorded auth verification failed"))"#;
    assert_eq!(got, [r#"Ok(Object {"sub": String("u2")})"#, failed, failed].join(" "));
}

#[tokio::test]
async fn verify_runs_outside_an_op() {
    assert_eq!(reproit::verify_auth("t", |t| Ok::<_, ()>(t.len())).unwrap(), 1);
}

/// Two reads of `flags`, one of `hits`, and one under a name that is never recorded.
async fn values_route() -> Json<Value> {
    let flags = || reproit::record_value("flags", || json!({"beta": "live"}));
    let hits = reproit::record_value("hits", || 7_u32);
    let bad = reproit::record_value("a\nb", || 1_u8);
    Json(json!([flags(), flags(), hits, bad]))
}

#[tokio::test]
async fn record_sends_values_by_name_in_read_order() {
    let (addr, frames) = fake(record_ok).await;
    let got = json_call(&app(&addr, Mode::Record), get_req("/values", None)).await;
    assert_eq!(got, json!([{"beta": "live"}, {"beta": "live"}, 7, 1]));
    let values = &frames_of(&frames, "end", 1).await[0]["ticks"]["values"];
    assert_eq!(*values, json!({"flags": [{"beta": "live"}, {"beta": "live"}], "hits": [7]}));
}

/// A spent list, a name with no recording, and a value that no longer fits all call `f`.
#[tokio::test]
async fn replay_serves_recorded_values_then_falls_back_to_the_real_read() {
    let ticks = json!({"values": {"flags": [{"beta": "rec"}], "hits": ["not a number"]}});
    let (addr, frames) = fake(replay_with(ticks)).await;
    let got = json_call(&app(&addr, Mode::Replay), get_req("/values", Some("o"))).await;
    assert_eq!(got, json!([{"beta": "rec"}, {"beta": "live"}, 7, 1]));
    assert_eq!(frames_of(&frames, "end", 1).await[0]["ticks"].get("values"), None);
}

#[tokio::test]
async fn record_value_outside_an_op_only_calls_f() {
    assert_eq!(reproit::record_value("flags", || vec![1, 2]), vec![1, 2]);
}

/// One `GET /r` that answers a JSON body of `size` bytes plus padding. Returns the `end` outcome
/// and the length of the body the client got. The engine answers `start` with `start_reply`.
async fn response_outcome(mode: Mode, start_reply: Value, size: usize) -> (Value, usize) {
    let (addr, frames) = fake(move |f| match f["t"].as_str() {
        Some("start") => Some(start_reply.clone()),
        _ => Some(json!({"t": "ok"})),
    })
    .await;
    let router = Router::new()
        .route(
            "/r",
            get(move || async move {
                let body = format!("{{\"pad\":\"{}\"}}", "x".repeat(size));
                ([("content-type", "application/json"), ("x-app", "1")], body)
            }),
        )
        .layer(ReproitLayer::new(&addr, mode));
    let got = call(&router, get_req("/r", Some("op1"))).await.1.len();
    (frames_of(&frames, "end", 1).await[0]["outcome"].clone(), got)
}

fn ok_asking(flag: Option<bool>) -> Value {
    flag.map_or(json!({"t": "ok"}), |f| json!({"t": "ok", "capture_response": f}))
}

#[tokio::test]
async fn response_is_captured_when_the_engine_asks() {
    let (outcome, _) = response_outcome(Mode::Record, ok_asking(Some(true)), 3).await;
    let expect = json!({"status": 200, "headers": [["content-type", "application/json"],
        ["x-app", "1"]], "body": {"text": "{\"pad\":\"xxx\"}"}});
    assert_eq!(outcome["response"], expect);
}

#[tokio::test]
async fn response_is_left_out_without_the_flag() {
    for reply in [ok_asking(None), ok_asking(Some(false))] {
        let (outcome, _) = response_outcome(Mode::Record, reply, 3).await;
        assert!(outcome.get("response").is_none(), "{outcome}");
    }
}

#[tokio::test]
async fn response_over_the_cap_is_left_out_and_still_served() {
    let (outcome, got) = response_outcome(Mode::Record, ok_asking(Some(true)), 4 << 20).await;
    assert!(outcome.get("response").is_none());
    assert_eq!(got, (4 << 20) + 10, "the client gets the whole body");
}

#[tokio::test]
async fn replay_always_captures_the_response() {
    let reply = json!({"t": "ticks", "ticks": {}});
    let (outcome, _) = response_outcome(Mode::Replay, reply, 3).await;
    assert_eq!(outcome["response"]["body"], json!({"text": "{\"pad\":\"xxx\"}"}));
}
