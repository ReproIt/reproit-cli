//! Trial 22 (decision 254): a prefix operation whose masked input takes
//! another path in replay. `name` next to `email` is a person field, so the
//! request `{"name": "log-bug"}` replays with a mask, and the app no longer
//! takes its early return: it writes to MySQL and calls a webhook that the
//! capture holds only for the earlier request. That operation diverges with
//! or without a fix in the target. A replay that gives `still_fails` with the
//! same ended operations is the baseline, and the same replay after a code
//! change then gives `fixed`. Seeded replay proves a query fix, and strict
//! replay a code fix.
//!
//! The test binary is also the app: `app` is an ignored test that runs only
//! when `REPROIT_MODE` is set. The CLI binary must be built
//! (`cargo build -p reproit-cli`). Without Docker the test is skipped.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use axum::extract::{Path as Segment, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use reproit::sqlx::{MySqlPool, query, query_as, raw_sql};
use reproit_record::{Capture, Label, decode_capture};
use serde_json::{Value, json};

static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

const DEADLINE: Duration = Duration::from_secs(30);
const COMMAND_TIME: Duration = Duration::from_secs(600);
const MYSQL_START: Duration = Duration::from_secs(180);
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";
const MIGRATION: &str = "CREATE TABLE IF NOT EXISTS customers (
    id BIGINT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(160), email VARCHAR(255) UNIQUE,
    address VARCHAR(512))";

#[derive(Clone)]
struct App {
    pool: MySqlPool,
    http: reproit::http::Client,
    hook: String,
}

#[derive(serde::Deserialize, serde::Serialize, sqlx::FromRow)]
struct Customer {
    name: String,
    email: String,
    address: String,
}

type Reply = Result<Json<Value>, StatusCode>;

fn failed(error: impl std::fmt::Display) -> StatusCode {
    tracing::error!(%error, "request failed");
    StatusCode::INTERNAL_SERVER_ERROR
}

/// The trial app: a planted log bug, then a write and a webhook call.
async fn create(State(app): State<App>, Json(customer): Json<Customer>) -> Reply {
    if customer.name == "log-bug" {
        tracing::error!("notification dispatch failed, returning success anyway");
        return Ok(Json(json!({"ok": true})));
    }
    let mut tx = app.pool.begin().await.map_err(failed)?;
    let sql = "INSERT INTO customers(name,email,address) VALUES(?,?,?)";
    let done = query(sql).bind(&customer.name).bind(&customer.email);
    let done = done.bind(&customer.address).execute(&mut *tx).await;
    let id = done.map_err(failed)?.last_insert_id();
    tx.commit().await.map_err(failed)?;
    let _ = app.http.get(&app.hook).send().await;
    Ok(Json(json!({"id": id})))
}

/// The same planted log bug with only a webhook call, so its operation
/// diverges at an HTTP call and replay stays strict.
async fn ping(State(app): State<App>, Json(customer): Json<Customer>) -> Reply {
    if customer.name == "log-bug" {
        tracing::error!("ping dropped");
        return Ok(Json(json!({"ok": true})));
    }
    let _ = app.http.get(&app.hook).send().await;
    Ok(Json(json!({"pinged": true})))
}

/// The query bug of trial 22: the email is looked up in `address`.
async fn by_email(State(app): State<App>, Segment(email): Segment<String>) -> Reply {
    let column = if Path::new("fixed-sql").exists() {
        "email"
    } else {
        "address"
    };
    let sql = format!("SELECT name,email,address FROM customers WHERE {column} = ? LIMIT 1");
    let found = query_as::<_, Customer>(&sql)
        .bind(email)
        .fetch_optional(&app.pool)
        .await;
    match found.map_err(failed)? {
        Some(customer) => Ok(Json(json!(customer))),
        None => Err(failed("customer query returned no row")),
    }
}

/// A code bug with the same query before and after the fix: strict replay.
async fn latest(State(app): State<App>) -> Reply {
    let sql = "SELECT name,email,address FROM customers ORDER BY id DESC LIMIT 1";
    let found = query_as::<_, Customer>(sql).fetch_optional(&app.pool).await;
    let customer = found.map_err(failed)?.ok_or(StatusCode::NOT_FOUND)?;
    if !Path::new("fixed-code").exists() {
        return Err(failed("latest customer has no phone"));
    }
    Ok(Json(json!({"email": customer.email})))
}

#[test]
#[ignore = "the app process of the prefix divergence test"]
fn app() {
    if std::env::var("REPROIT_MODE").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    {
        use tracing_subscriber::prelude::*;
        let output = tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .finish();
        output.with(reproit::log::Layer).init();
    }
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    let runtime = runtime.enable_all().build().unwrap();
    runtime.block_on(async {
        let url = reproit::env::var("MYSQL_URL").unwrap();
        let pool = MySqlPool::connect(&url).await.unwrap();
        raw_sql(MIGRATION).execute(&pool).await.unwrap();
        let hook = reproit::env::var("HOOK_URL").unwrap();
        let http = reproit::http::Client::new();
        let router = Router::new()
            .route("/customers", post(create))
            .route("/pings", post(ping))
            .route("/customers/by-email/{email}", get(by_email))
            .route("/customers/latest", get(latest))
            .with_state(App { pool, http, hook })
            .layer(reproit::Layer::new());
        let port: u16 = std::env::var("APP_PORT").map_or(0, |port| port.parse().unwrap());
        reproit::serve(("127.0.0.1", port), router).await.unwrap();
    });
}

/// Runs `command` with its output in files, and stops it after `COMMAND_TIME`.
fn run(command: &mut Command) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let (out, err) = (dir.path().join("out"), dir.path().join("err"));
    command.stdin(Stdio::null());
    command.stdout(File::create(&out).unwrap());
    command.stderr(File::create(&err).unwrap());
    let mut child = Killed(command.spawn().unwrap());
    let deadline = Instant::now() + COMMAND_TIME;
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "{command:?} did not end in {COMMAND_TIME:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
    (status.success(), format!("{}{}", text(&out), text(&err)))
}

/// A child process, killed by its PID when the test ends.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A MySQL 8 container, removed when the test ends.
struct Mysql {
    name: String,
    port: u16,
}

impl Mysql {
    fn start() -> Mysql {
        let name = format!("reproit-prefix-mysql-{}", std::process::id());
        let args = [
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "-e",
            "MYSQL_ALLOW_EMPTY_PASSWORD=yes",
        ];
        let args = [
            &args[..],
            &[
                "-e",
                "MYSQL_DATABASE=app",
                "-p",
                "127.0.0.1::3306",
                "mysql:8",
            ],
        ];
        let (started, out) = run(Command::new("docker").args(args.concat()));
        let mut mysql = Mysql { name, port: 0 };
        assert!(started, "docker run: {out}");
        let (_, out) = run(Command::new("docker").args(["port", &mysql.name, "3306/tcp"]));
        let first = out.lines().next().unwrap_or_default();
        mysql.port = first.rsplit(':').next().unwrap().trim().parse().unwrap();
        let deadline = Instant::now() + MYSQL_START;
        let probe = [
            "exec",
            &mysql.name,
            "mysql",
            "-h127.0.0.1",
            "-uroot",
            "-e",
            "SELECT 1",
        ];
        while !run(Command::new("docker").args(probe)).0 {
            assert!(Instant::now() < deadline, "MySQL did not start");
            std::thread::sleep(Duration::from_millis(250));
        }
        mysql
    }
}

impl Drop for Mysql {
    fn drop(&mut self) {
        let mut rm = Command::new("docker");
        rm.args(["rm", "-f", "-v", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = rm.status();
    }
}

fn docker_available() -> bool {
    let mut info = Command::new("docker");
    info.arg("info").stdout(Stdio::null()).stderr(Stdio::null());
    info.status().is_ok_and(|status| status.success())
}

fn cli() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let name = format!("reproit{}", std::env::consts::EXE_SUFFIX);
    let found = exe
        .ancestors()
        .map(|dir| dir.join(&name))
        .find(|cli| cli.is_file());
    found.expect("build the CLI first: cargo build -p reproit-cli")
}

fn reproit(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new(cli());
    command.args(args).current_dir(dir);
    let (_, out) = run(command.env("REPROIT_PRIVATE_KEY", &SEAL.1));
    println!("reproit {}: {}", args.join(" "), out.trim());
    out
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A webhook that answers each request with 200, on a thread of the test.
fn webhook() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/notify", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            stream.set_read_timeout(Some(DEADLINE)).unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
        }
    });
    url
}

/// The status of one request, once the app listens.
fn send(port: u16, method: &str, path: &str, body: &Value) -> u16 {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            stream.set_read_timeout(Some(DEADLINE)).unwrap();
            let body = body.to_string();
            let request = format!(
                "{method} {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\ncontent-type: \
                 application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            return response
                .get(9..12)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
        assert!(Instant::now() < deadline, "the app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn captures(dir: &Path) -> Vec<Capture> {
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&SEAL.1)).unwrap();
    let entries = std::fs::read_dir(dir.join(".reproit/captures")).into_iter();
    let paths = entries.flatten().map(|entry| entry.unwrap().path());
    let json = paths.filter(|path| path.extension().is_some_and(|ext| ext == "json"));
    let open = |path| decode_capture(&opener.open(&std::fs::read(path).unwrap()).unwrap());
    json.map(|path| open(path).unwrap()).collect()
}

type Request<'a> = (&'a str, &'a str, Value, u16);

/// A project whose app is this test binary, and the failure capture of the
/// last request.
fn record(port: u16, requests: &[Request]) -> (tempfile::TempDir, Capture) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let exe = std::env::current_exe().unwrap();
    let start = format!("'{}' --ignored --exact app --nocapture", exe.display());
    let config = format!(
        "[app]\nstart = \"{start}\"\n\n[sink]\npublic_key = \"{}\"\n",
        SEAL.0
    );
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let app_port = free_port();
    let mut app = Command::new(&exe);
    app.args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir);
    app.env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"));
    app.env("APP_PORT", app_port.to_string())
        .env("REPROIT_REDACT_KEY", REDACT_KEY);
    app.env("MYSQL_URL", format!("mysql://root@127.0.0.1:{port}/app"));
    app.env("HOOK_URL", webhook())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _app = Killed(app.spawn().unwrap());
    for (method, path, body, status) in requests {
        assert_eq!(
            send(app_port, method, path, body),
            *status,
            "{method} {path}"
        );
    }
    let (_, last, ..) = requests.last().unwrap();
    let deadline = Instant::now() + DEADLINE;
    loop {
        let found = captures(dir).into_iter().find(|capture| {
            capture.label == Label::Failure && capture.target.name.starts_with("GET")
        });
        if let Some(capture) = found {
            return (project, capture);
        }
        assert!(Instant::now() < deadline, "no failure capture of {last}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn customer(name: &str, email: &str) -> Value {
    json!({"name": name, "email": email, "address": "1 Main Street"})
}

#[test]
fn a_prefix_request_with_a_masked_branch_does_not_hide_a_fix() {
    if !docker_available() {
        eprintln!("SKIPPED: Docker is absent");
        return;
    }
    cli();
    let mysql = Mysql::start();
    let email = "ann@example.com";
    let log_bug = customer("log-bug", "bob@example.com");
    // Seeded replay: the trial shape, and a query fix.
    let requests = [
        ("POST", "/customers", customer("Ann Lee", email), 200),
        ("POST", "/customers", log_bug.clone(), 200),
        (
            "GET",
            "/customers/by-email/ann@example.com",
            Value::Null,
            500,
        ),
    ];
    let (project, capture) = record(mysql.port, &requests);
    let (dir, id) = (project.path(), capture.id.to_string());
    let names: Vec<&str> = capture.prefix.iter().map(|op| op.name.as_str()).collect();
    assert_eq!(names, ["POST /customers", "POST /customers"]);
    // The cause: replay sends the mask of the person field, never "log-bug".
    let input = serde_json::to_value(&capture.prefix[1].input).unwrap();
    let name = input["input"]["body"]["value"]["name"]
        .as_str()
        .unwrap_or_default();
    assert!(name.starts_with("redacted-"), "{input}");
    std::fs::write(dir.join("fixed-sql"), "").unwrap();
    let out = reproit(dir, &["fix", &id]);
    assert!(
        out.contains("diverged (seeded)") && out.contains("before the fix"),
        "{out}"
    );
    std::fs::remove_file(dir.join("fixed-sql")).unwrap();
    let out = reproit(dir, &["fix", &id]);
    assert!(out.contains("still_fails (seeded)"), "{out}");
    std::fs::write(dir.join("fixed-sql"), "").unwrap();
    let out = reproit(dir, &["fix", &id]);
    assert!(
        out.contains("fixed (seeded)") && out.contains("h1 (POST /customers)"),
        "{out}"
    );
    let out = reproit(dir, &["keep", &id]);
    assert!(out.contains("fixed (seeded)"), "{out}");
    let out = reproit(dir, &["check"]);
    assert!(out.contains("ok   fixed (seeded)"), "{out}");
    // Strict replay: the ended operation diverges at its webhook call, and
    // a code fix with the same query.
    let requests = [
        (
            "POST",
            "/customers",
            customer("Cy Doe", "cy@example.com"),
            200,
        ),
        ("POST", "/pings", customer("Ann Lee", email), 200),
        ("POST", "/pings", log_bug, 200),
        ("GET", "/customers/latest", Value::Null, 500),
    ];
    let (project, capture) = record(mysql.port, &requests);
    let (dir, id) = (project.path(), capture.id.to_string());
    let out = reproit(dir, &["fix", &id]);
    assert!(
        out.contains("still_fails (recorded)") && out.contains("h2 (POST /pings)"),
        "{out}"
    );
    std::fs::write(dir.join("fixed-code"), "").unwrap();
    let out = reproit(dir, &["fix", &id]);
    assert!(
        out.contains("fixed (recorded)") && out.contains("h2 (POST /pings)"),
        "{out}"
    );
    let out = reproit(dir, &["keep", &id]);
    assert!(out.contains(" fixed"), "{out}");
    let out = reproit(dir, &["check"]);
    assert!(out.contains("ok   fixed"), "{out}");
}
