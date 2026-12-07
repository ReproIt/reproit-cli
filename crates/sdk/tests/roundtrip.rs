//! Records real requests in one process, then replays each capture in a new
//! process through the real replay server. The test binary is also the app:
//! `app` is an ignored test that runs only when `ROUNDTRIP_APP` is set.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::{get, post};
use reproit_engine::compare::{ReplayEnd, compare};
use reproit_engine::matcher::Matcher;
use reproit_engine::serve::{ENV_MODE, ENV_SOCKET, ENV_TOKEN, ReplayServer};
use reproit_record::{Body, Capture, Label, OperationKind, Replayability, Verdict, decode_capture};
use serde_json::{Value, json};

/// A key pair made at run time, so no private key is committed.
static KEYS: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// Writes `reproit.toml` with the test public key, so captures are written.
fn write_config(dir: &Path, config: &str) {
    let sealed = format!("{config}[sink]\npublic_key = \"{}\"\n", KEYS.0);
    std::fs::write(dir.join("reproit.toml"), sealed).unwrap();
}

fn opened(sealed: &[u8]) -> Capture {
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&KEYS.1)).unwrap();
    decode_capture(&opener.open(sealed).unwrap()).unwrap()
}

const KEY: &[u8] = b"roundtrip-jwt-key";
/// The `REPROIT_REDACT_KEY` of the recording app: record mode needs one
/// (decision 222).
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";

async fn work() -> axum::Json<Value> {
    let wall = reproit::time::now();
    let utc = reproit::time::utc();
    let started = reproit::time::Instant::now();
    let random = reproit::rand::u64();
    let id = reproit::uuid::new_v4();
    let secret = reproit::env::var("ROUNDTRIP_SECRET").unwrap_or_default();
    // Replay reads the environment value as a mask: the claims are digested
    // after redaction, so `jwt_sign` still matches (step 13 trial).
    let claims = json!({ "sub": "7", "exp": 4_102_444_800_u64, "email": secret });
    let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    let token = reproit::crypto::jwt_encode(&header, &claims, KEY).unwrap_or_default();
    let validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    let decoded: Value =
        reproit::crypto::jwt_decode(&token, KEY, &validation).unwrap_or(Value::Null);
    let hash = reproit::crypto::argon2_hash("hunter22").unwrap_or_default();
    let valid = reproit::crypto::argon2_verify("hunter22", &hash).unwrap_or(false);
    // Replay returns the masked hash, which must still parse.
    let parses = argon2::password_hash::PasswordHash::new(&hash).is_ok();
    // The `argon2::Argon2` form with the app's salt: replay gives the masked
    // hash, which must still be a `PasswordHashString`.
    let salt = argon2::password_hash::SaltString::encode_b64(b"roundtrip-salt").unwrap();
    let app_salt = reproit::crypto::Argon2::default().hash_password(b"hunter22", &salt);
    let (first, second) = tokio::join!(
        async {
            reproit::time::sleep(Duration::from_millis(30)).await;
            "slow"
        },
        async {
            reproit::time::sleep(Duration::from_millis(5)).await;
            "fast"
        }
    );
    let child = reproit::spawn(async { reproit::rand::u64() })
        .await
        .unwrap_or_default();
    let timed = reproit::time::timeout(Duration::from_secs(5), async { 1 })
        .await
        .is_ok();
    axum::Json(json!({
        "wall": wall.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()).to_string(),
        "utc": utc.to_rfc3339(),
        "elapsed": started.elapsed().as_nanos().to_string(),
        "random": random.to_string(),
        "id": id.to_string(),
        "has_secret": !secret.is_empty(),
        "claims": decoded,
        "valid": valid,
        "parses": parses,
        "app_salt_hashed": app_salt.is_ok(),
        "sleeps": [first, second],
        "child": child.to_string(),
        "timed": timed,
    }))
}

/// A price from a long float in the request (decision 219): replay must
/// send the rate raw, or the price changes.
async fn price(axum::Json(body): axum::Json<Value>) -> String {
    let rate = body["rate"].as_f64().unwrap_or_default();
    let quantity = body["quantity"].as_f64().unwrap_or_default();
    let big = body["big"].as_str().unwrap_or_default();
    format!("rate {rate} big {big} price {}", rate * quantity)
}

/// Echoes cards with spaces, dashes, in quotes, and in a CSV row: each one is
/// masked.
async fn cards(axum::Json(body): axum::Json<Value>) -> String {
    let field = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
    format!(
        "cards {} {} \"{}\"\nid,pan\n7,{}",
        field("spaced"),
        field("dashed"),
        field("quoted"),
        field("csv")
    )
}

/// Echoes the order of trial 17: the replayed app gets the masked name and
/// address, and answers with the masks that the capture holds (decision 221).
async fn order(axum::Json(body): axum::Json<Value>) -> String {
    let field = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
    format!(
        "order of {} for {} to {}",
        field("product_name"),
        field("customer_name"),
        field("shipping_address")
    )
}

async fn boom() -> &'static str {
    let _ = reproit::rand::u64();
    panic!("boom")
}

/// `boom` after a fix that reads a variable the capture never read.
async fn fixed_boom() -> String {
    let _ = reproit::rand::u64();
    let url = reproit::env::var("PAYMENTS_URL").unwrap_or_default();
    format!("{url}/charges")
}

async fn check() -> &'static str {
    reproit::fail("invariant broken");
    "looks fine"
}

/// The email of the error log of `logged`: the app log masks it (decision 257).
const LOGGED_EMAIL: &str = "jane.doe@corp.io";

/// Catches an error, logs it, and answers 200.
async fn logged() -> &'static str {
    let _ = reproit::rand::u64();
    tracing::error!(
        code = 7,
        customer_email = LOGGED_EMAIL,
        "lookup failed for {LOGGED_EMAIL}"
    );
    "fallback"
}

/// An event stream that never ends: the client must get its first event
/// while the stream is open.
async fn events() -> axum::response::Response {
    let first = Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"data: one\n\n"));
    let open = futures_util::StreamExt::chain(
        futures_util::stream::iter([first]),
        futures_util::stream::pending(),
    );
    axum::response::Response::builder()
        .header("Content-Type", "Text/Event-Stream; charset=utf-8")
        .body(axum::body::Body::from_stream(open))
        .unwrap()
}

#[test]
#[ignore = "the app process of record_then_replay"]
fn app() {
    if std::env::var("ROUNDTRIP_APP").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    // The subscriber of trial 19, then as `reproit init` edits it (decision
    // 235). The first writes to stdout, which the tests drop. The second
    // masks each line and writes it to `app.stderr` (decision 257).
    if std::env::var_os("ROUNDTRIP_NO_LOG_LAYER").is_some() {
        tracing_subscriber::fmt().init();
    } else {
        use tracing_subscriber::prelude::*;
        tracing_subscriber::fmt()
            .with_writer(|| reproit::log::Mask(std::io::stderr()))
            .finish()
            .with(reproit::log::Layer)
            .init();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let boom = match std::env::var_os("ROUNDTRIP_FIXED") {
        Some(_) => get(fixed_boom),
        None => get(boom),
    };
    runtime.block_on(async {
        let router = Router::new()
            .route("/work", get(work))
            .route("/boom", boom)
            .route("/check", get(check))
            .route("/logged", get(logged))
            .route("/events", get(events))
            .route("/price", post(price))
            .route("/cards", post(cards))
            .route("/order", post(order))
            .layer(tower_http::catch_panic::CatchPanicLayer::new())
            .layer(reproit::Layer::new());
        let port: u16 = std::env::var("ROUNDTRIP_PORT").map_or(0, |port| port.parse().unwrap());
        // A listener that the app binds itself, as with `axum::serve`. In replay
        // it gets no request: the requests come over the replay socket.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await;
        reproit::serve(listener.unwrap(), router).await.unwrap();
    });
}

fn spawn_app(dir: &Path, mode: &[(&str, String)]) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("ROUNDTRIP_APP", "1")
        .env("ROUNDTRIP_SECRET", "s3cret-value")
        .env("REPROIT_REDACT_KEY", REDACT_KEY)
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.join("app.stderr")).unwrap());
    for (name, value) in mode {
        command.env(name, value);
    }
    command.spawn().unwrap()
}

fn get_status(port: u16, path: &str) -> u16 {
    let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
    request_status(port, &request)
}

fn post_status(port: u16, path: &str, body: &str) -> u16 {
    let length = body.len();
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n\
         content-length: {length}\r\nconnection: close\r\n\r\n{body}"
    );
    request_status(port, &request)
}

/// Sends a whole HTTP request and returns the status.
fn request_status(port: u16, request: &str) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            return response[9..12].parse().unwrap();
        }
        assert!(Instant::now() < deadline, "app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn wait_for_captures(dir: &Path, count: usize) -> Vec<Capture> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let captures: Vec<Capture> = std::fs::read_dir(dir.join(".reproit/captures"))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                    .map(|e| opened(&std::fs::read(e.path()).unwrap()))
                    .collect()
            })
            .unwrap_or_default();
        if captures.len() >= count {
            return captures;
        }
        assert!(
            Instant::now() < deadline,
            "only {} captures",
            captures.len()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn replay(dir: &Path, capture: &Capture, fixed: bool) -> ReplayEnd {
    let socket = dir.join(format!("{}-{fixed}.sock", capture.id));
    let server = ReplayServer::bind(&socket, "token".into(), Matcher::new(capture)).unwrap();
    let mut mode = vec![
        (ENV_MODE, "replay".to_owned()),
        (ENV_SOCKET, socket.display().to_string()),
        (ENV_TOKEN, "token".to_owned()),
    ];
    if fixed {
        mode.push(("ROUNDTRIP_FIXED", "1".to_owned()));
    }
    let mut child = spawn_app(dir, &mode);
    let mut control = server.accept_control(Duration::from_secs(20)).unwrap();
    for operation in capture
        .prefix
        .iter()
        .filter(|op| op.kind() == OperationKind::Http)
    {
        control.run(operation, Duration::from_secs(20)).unwrap();
    }
    let ran = control
        .run(&capture.target, Duration::from_secs(20))
        .unwrap();
    control.shutdown();
    let _ = child.wait();
    match server.divergence_since(0) {
        Some(divergence) => ReplayEnd::Diverged(divergence),
        None => ReplayEnd::Outcome {
            outcome: ran.outcome,
            handled: ran.handled,
            peak_memory_bytes: ran.peak_memory_bytes,
        },
    }
}

#[test]
fn record_then_replay() {
    let dir = tempfile::tempdir().unwrap();
    let config = "[app]\nstart = \"x\"\n[redact]\nfields = [\"$.email\"]\n";
    write_config(dir.path(), config);
    let port = free_port();
    let mut app = spawn_app(
        dir.path(),
        &[
            (ENV_MODE, "record".into()),
            ("ROUNDTRIP_PORT", port.to_string()),
        ],
    );
    assert_eq!(get_status(port, "/work"), 200);
    assert_eq!(get_status(port, "/boom"), 500);
    assert_eq!(get_status(port, "/check"), 200);
    assert_eq!(get_status(port, "/logged"), 200);
    assert_eq!(post_status(port, "/price", PRICE_BODY), 200);
    assert_eq!(post_status(port, "/cards", CARDS_BODY), 200);
    assert_eq!(post_status(port, "/order", ORDER_BODY), 200);
    let captures = wait_for_captures(dir.path(), 7);
    let _ = app.kill();
    let _ = app.wait();

    let text: String = captures
        .iter()
        .map(|c| serde_json::to_string(c).unwrap())
        .collect();
    assert!(!text.contains("s3cret-value"), "environment value leaked");
    numbers_raw_and_cards_masked(&captures);
    person_fields_masked(&captures);
    for capture in &captures {
        let end = replay(dir.path(), capture, false);
        let verdict = compare(capture, &end, &[]).verdict;
        let expected = match capture.label {
            Label::Success => Verdict::Same,
            Label::Failure => Verdict::StillFails,
        };
        assert_eq!(
            verdict, expected,
            "{} {}: {end:?}",
            capture.id, capture.target.name
        );
    }
    // Regression (trial 9): a fix that reads a variable the capture never
    // read stops replay with `diverged` that names the variable. Replay
    // answered "not present" before, so the fix looked like another failure.
    let boom = captures.iter().find(|c| c.target.name == "GET /boom");
    let end = replay(dir.path(), boom.unwrap(), true);
    let named = matches!(&end, ReplayEnd::Diverged(d) if d.reason == "env PAYMENTS_URL");
    assert!(named, "{end:?}");
    let work = captures
        .iter()
        .find(|c| c.target.name == "GET /work")
        .unwrap();
    let kinds: Vec<&str> = work
        .target
        .effects
        .iter()
        .map(|e| e.kind().as_str())
        .collect();
    for kind in ["clock", "random", "env", "crypto", "timer", "spawn"] {
        assert!(kinds.contains(&kind), "no {kind} effect in {kinds:?}");
    }
    // A hash output is a secret, masked with the shape of a PHC string.
    let hashed = work.target.effects.iter().find_map(|e| match &e.call {
        reproit_record::Call::Crypto { op, .. } if op == "argon2_hash" => {
            e.result["ok"]["output"].as_str()
        }
        _ => None,
    });
    let hashed = hashed.expect("an argon2_hash effect");
    let hash_calls = work.target.effects.iter().filter(
        |e| matches!(&e.call, reproit_record::Call::Crypto { op, .. } if op == "argon2_hash"),
    );
    assert_eq!(
        hash_calls.count(),
        2,
        "argon2_hash and Argon2::hash_password"
    );
    assert!(reproit_engine::redact::is_masked(hashed), "{hashed}");
    assert!(
        argon2::password_hash::PasswordHash::new(hashed).is_ok(),
        "{hashed}"
    );
    let Body::Json { value } = &work.expected.body else {
        panic!("json body expected");
    };
    assert_eq!(
        (&value["valid"], &value["parses"], &value["app_salt_hashed"]),
        (&json!(true), &json!(true), &json!(true))
    );
    let logged = captures
        .iter()
        .find(|c| c.target.name == "GET /logged")
        .unwrap();
    let error = logged.target.outcome.error.as_ref().unwrap();
    assert_eq!(
        (logged.label, error.error_type.as_str()),
        (Label::Failure, "error_log")
    );
    assert!(
        error.message.starts_with("lookup failed for redacted-"),
        "{}",
        error.message
    );
}

/// The request bodies of decision 219: a long float and a decimal whose
/// whole part passes the card rule, and the cards that must stay masked. The
/// CSV row has its own card, so no other form masks it (decision 220).
const PRICE_BODY: &str = r#"{"rate":0.24285714285714285,"quantity":70,"big":"4111111111111111.5"}"#;
const CARDS_BODY: &str = r#"{"spaced":"4111 1111 1111 1111","dashed":"4111-1111-1111-1111","quoted":"4111111111111111","csv":"5555555555554444,123"}"#;

/// The order body of trial 17 (decision 221).
const ORDER_BODY: &str =
    r#"{"customer_name":"Jane  Doe","shipping_address":"1 Main St","product_name":"Blue Mug"}"#;

/// The mask that the recording app gives `text`.
fn masked(text: &str) -> String {
    let key = reproit_engine::redact::checked_key(REDACT_KEY.as_bytes()).ok();
    reproit_engine::redact::Redactor::with_key(reproit_record::config::Redact::default(), key)
        .mask(text)
}

/// The name and the address of the order are masked with no `[redact]`
/// rule, also where the answer echoes them. The answer then gets its
/// default mask (decision 244), made from the text with their masks.
fn person_fields_masked(captures: &[Capture]) {
    let order = captures.iter().find(|c| c.target.name == "POST /order");
    let order = serde_json::to_string(order.unwrap()).unwrap();
    for raw in ["Jane", "Main St", "Blue Mug"] {
        assert!(!order.contains(raw), "{raw} leaked: {order}");
    }
    let (name, address) = (masked("jane doe"), masked("1 main st"));
    let answer = masked(&format!("order of Blue Mug for {name} to {address}"));
    assert!(order.contains(&answer), "{order}");
}

/// The rate and the decimal stay raw in the request, so the replayed price
/// is the same, and each card form is masked. The text body gets its
/// default mask (decision 244).
fn numbers_raw_and_cards_masked(captures: &[Capture]) {
    let route = |name: &str| {
        let capture = captures.iter().find(|c| c.target.name == name).unwrap();
        serde_json::to_string(capture).unwrap()
    };
    let price = route("POST /price");
    let expected = format!(
        "rate 0.24285714285714285 big 4111111111111111.5 price {}",
        0.242_857_142_857_142_85_f64 * 70.0
    );
    for raw in [
        r#""rate":0.24285714285714285"#,
        r#""big":"4111111111111111.5""#,
    ] {
        assert!(price.contains(raw), "{raw} changed: {price}");
    }
    assert!(
        price.contains(&masked(&expected)),
        "{expected} changed: {price}"
    );
    let cards = route("POST /cards");
    for card in [
        "4111 1111",
        "4111-1111",
        "4111111111111111",
        "5555555555554444",
    ] {
        assert!(!cards.contains(card), "{card} leaked: {cards}");
    }
}

/// With `error_logs = false` an error log is no failure: the request is a
/// success with a new path, so it is uploaded as a success.
#[test]
fn error_logs_off_gives_no_failure() {
    let dir = tempfile::tempdir().unwrap();
    let config = "[app]\nstart = \"x\"\n[capture]\nerror_logs = false\n";
    write_config(dir.path(), config);
    let port = free_port();
    let record = [
        (ENV_MODE, "record".into()),
        ("ROUNDTRIP_PORT", port.to_string()),
    ];
    let mut app = spawn_app(dir.path(), &record);
    assert_eq!(get_status(port, "/logged"), 200);
    assert_eq!(get_status(port, "/check"), 200);
    let captures = wait_for_captures(dir.path(), 2);
    let _ = app.kill();
    let _ = app.wait();
    let failures: Vec<&str> = (captures.iter())
        .filter(|c| c.label == Label::Failure)
        .map(|c| c.target.name.as_str())
        .collect();
    assert_eq!(failures, ["GET /check"]);
}

/// Decision 235 (trial 19): the app answers 200 and logs `tracing::error!`.
/// With `reproit::log::Layer` that is a failure capture. Without it, the app
/// warns once as it starts to serve, and the capture is a success.
#[test]
fn an_error_log_fails_with_the_log_layer_and_warns_without_it() {
    let warning = "reproit: error logs make no failure captures";
    for layer in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "[app]\nstart = \"x\"\n");
        let port = free_port();
        let mut mode = vec![
            (ENV_MODE, "record".into()),
            ("ROUNDTRIP_PORT", port.to_string()),
        ];
        if !layer {
            mode.push(("ROUNDTRIP_NO_LOG_LAYER", "1".into()));
        }
        let mut app = spawn_app(dir.path(), &mode);
        assert_eq!(get_status(port, "/logged"), 200);
        let captures = wait_for_captures(dir.path(), 1);
        let _ = app.kill();
        let _ = app.wait();
        let logged = captures.iter().find(|c| c.target.name == "GET /logged");
        let expected = if layer {
            Label::Failure
        } else {
            Label::Success
        };
        assert_eq!(logged.unwrap().label, expected, "layer {layer}");
        let said = std::fs::read_to_string(dir.path().join("app.stderr")).unwrap();
        let warnings = said.matches(warning).count();
        assert_eq!(warnings, usize::from(!layer), "layer {layer}: {said}");
        if layer {
            // The log line has the mask that the capture has (decision 257).
            let error = logged.unwrap().target.outcome.error.as_ref().unwrap();
            let mask = error.message.split(' ').find(|w| w.ends_with(".invalid"));
            assert!(said.contains(mask.unwrap()), "{said}");
            assert!(!said.contains(LOGGED_EMAIL) && said.contains("lookup failed for"));
        }
    }
}

/// Regression (decision 196): the layer buffered the whole response, so an
/// event stream never reached the client. Its capture is unsupported,
/// because replay cannot reproduce a stream.
#[test]
fn an_event_stream_is_passed_on_and_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "[app]\nstart = \"x\"\n");
    let port = free_port();
    let record = [
        (ENV_MODE, "record".into()),
        ("ROUNDTRIP_PORT", port.to_string()),
    ];
    let mut app = spawn_app(dir.path(), &record);
    assert_eq!(get_status(port, "/check"), 200);
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(b"GET /events HTTP/1.1\r\nhost: x\r\n\r\n")
        .unwrap();
    let mut received = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !String::from_utf8_lossy(&received).contains("data: one") {
        let read = stream
            .read(&mut chunk)
            .expect("the first event within 10 s");
        assert!(read > 0, "the stream closed early");
        received.extend_from_slice(&chunk[..read]);
    }
    let captures = wait_for_captures(dir.path(), 2);
    let _ = app.kill();
    let _ = app.wait();
    let events = captures.iter().find(|c| c.target.name == "GET /events");
    let replayability = &events.expect("a capture of the stream").replayability;
    let unsupported = matches!(replayability, Replayability::Unsupported { reason }
        if reason.contains("server-sent event stream"));
    assert!(unsupported, "{replayability:?}");
}
