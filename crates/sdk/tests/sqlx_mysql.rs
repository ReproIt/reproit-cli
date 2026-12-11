//! `reproit::sqlx` MySQL against a real MySQL 8 in Docker, through the real
//! CLI (decision 215). The app records a column of each type, a write with
//! its `last_insert_id`, a duplicate key, and a bug: an order reads a
//! DECIMAL as `f64`, which `sqlx` refuses. `check` gives `same` for the
//! successes, `reproit <id>` gives `still_fails`, the fix gives `fixed`, `keep` keeps
//! it, and `check` passes. Seeded replay (decision 227) runs the order in a
//! new MySQL: before the fix it gives `still_fails (seeded)`, and a fix that
//! changes the SQL gives `fixed (seeded)`, which `keep` keeps.
//!
//! The test binary is also the app: `app` is an ignored test that runs only
//! when `REPROIT_MODE` is set, because replay passes no other variable. The
//! CLI binary must be built (`cargo build -p reproit-cli`). Without Docker
//! the test is skipped.

use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path as Segment, RawQuery};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use reproit::sqlx::mysql::MySqlArguments;
use reproit::sqlx::{MySqlPool, Row, query, query_as, query_scalar_with, raw_sql};
use reproit_record::{Call, Capture, Label, Replayability, System, decode_capture};
use serde_json::{Value, json};
use sqlx::mysql::types::MySqlTime;
use sqlx::types::chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use sqlx::types::{BigDecimal, Json};

mod common;

/// A key pair made at run time, so no private key is committed.
static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// Each request, capture wait, and app start.
const DEADLINE: Duration = Duration::from_secs(30);
/// Each CLI and Docker command.
const COMMAND_TIME: Duration = Duration::from_secs(600);
/// MySQL runs its init scripts, then starts again.
const MYSQL_START: Duration = Duration::from_secs(180);
/// The `REPROIT_REDACT_KEY` of the recording app: record mode needs one
/// (decision 222).
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";

const MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS products (sku VARCHAR(20) PRIMARY KEY,
        price DECIMAL(10, 2) NOT NULL, stock INT NOT NULL);
    INSERT IGNORE INTO products VALUES ('MUG-1', 12.50, 3);
    CREATE TABLE IF NOT EXISTS people (id INT PRIMARY KEY, name VARCHAR(20) NOT NULL);
    INSERT IGNORE INTO people VALUES (1, 'Ann Lee');
    CREATE TABLE IF NOT EXISTS users (id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
        email VARCHAR(40) NOT NULL UNIQUE, created DATETIME(6) NOT NULL);
    CREATE TABLE IF NOT EXISTS kinds (id BIGINT UNSIGNED PRIMARY KEY, tiny TINYINT,
        flag BOOLEAN, small SMALLINT, medium MEDIUMINT, num INT, big BIGINT, ratio FLOAT,
        share DOUBLE, price DECIMAL(10, 2), name VARCHAR(20), note TEXT,
        size ENUM('s', 'm l', 'xl'), tags SET('a', 'b', 'c'), doc JSON, raw VARBINARY(8),
        data BLOB, bits BIT(12), day DATE, at DATETIME(6), stamp TIMESTAMP NULL,
        span TIME(6), yr YEAR, nothing INT NULL);
    INSERT IGNORE INTO kinds VALUES (1, -128, true, -32768, -8388608, -2147483648,
        CAST(1 << 63 AS SIGNED), 1.5, 17e0 / 70, 12.30, 'héllo', 'long text',
        'm l', 'a,c', '{\"a\": [1]}', 0x00ff, 0xdeadbeef, b'000100000101', '2024-02-29',
        '2024-01-02 03:04:05.000006', '2024-01-02 03:04:05', '-838:59:58.000001', 2024,
        NULL);
    CREATE TABLE IF NOT EXISTS customers (id BIGINT PRIMARY KEY AUTO_INCREMENT,
        name VARCHAR(200), email VARCHAR(254), address VARCHAR(500));
    INSERT IGNORE INTO customers VALUES (1, 'Ann Lee', 'ann@example.com', '1 Main St');";

const KINDS_SQL: &str = "SELECT * FROM kinds WHERE id = ?";

/// One row of each MySQL type, decoded the ways app code decodes it.
async fn kinds(pool: &MySqlPool) -> Result<Value, reproit::sqlx::Error> {
    let row = query(KINDS_SQL).bind(1_u64).fetch_one(pool).await?;
    let hex = |bytes: Vec<u8>| hex::encode(bytes);
    let span: MySqlTime = row.get("span");
    Ok(json!({
        "id": row.get::<u64, _>("id"),
        "ints": [row.get::<i8, _>("tiny"), row.get::<i16, _>("small"),
            row.get::<i32, _>("medium"), row.get::<i32, _>("num"), row.get::<i64, _>("big")],
        "flag": row.get::<bool, _>("flag"),
        "ratio": row.get::<f32, _>("ratio"),
        // As bits: the text scrub takes the 17 digits of this fraction for
        // a card number in a text body.
        "share": format!("{:x}", row.get::<f64, _>("share").to_bits()),
        "price": row.get::<BigDecimal, _>("price").to_string(),
        "texts": [row.get::<String, _>("name"), row.get::<String, _>("note"),
            row.get::<String, _>("size"), row.get::<String, _>("tags")],
        "doc": row.get::<Json<Value>, _>("doc").0,
        "bytes": [hex(row.get("raw")), hex(row.get("data"))],
        "bits": row.get::<u64, _>("bits"),
        "day": row.get::<NaiveDate, _>("day").to_string(),
        "at": row.get::<NaiveDateTime, _>("at").to_string(),
        "stamp": row.get::<DateTime<Utc>, _>("stamp").to_rfc3339(),
        "span": [span.hours(), span.minutes(), span.seconds(), span.microseconds()],
        "yr": row.get::<u16, _>("yr"),
        "nothing": row.get::<Option<i32>, _>("nothing"),
    }))
}

/// A write gives its `last_insert_id`, and the same email again a
/// duplicate key, which the app tells by the MySQL error number. The email
/// comes from the query, so replay gives the app its mask.
async fn signup(pool: &MySqlPool, email: &str) -> Result<Value, reproit::sqlx::Error> {
    let sql = "INSERT INTO users (email, created) VALUES (?, ?)";
    let insert = || query(sql).bind(email).bind(reproit::time::utc());
    let done = insert().execute(pool).await?;
    let again = insert().execute(pool).await.unwrap_err();
    let id = done.last_insert_id();
    // `fixed-email` reads by the UNIQUE email, a key of the seeded schema
    // (decision 293).
    let read = if Path::new("fixed-email").exists() {
        query_as("SELECT email FROM users WHERE email = ?").bind(email)
    } else {
        query_as("SELECT email FROM users WHERE id = ?").bind(id)
    };
    let (email,): (String,) = read.fetch_one(pool).await?;
    Ok(json!({
        "rows": done.rows_affected(), "new": id > 0, "email": email,
        "duplicate": again.is_unique_violation(), "number": again.number(),
        "code": again.code(),
    }))
}

/// The bug: `price` is a DECIMAL, and `sqlx` gives no `f64` for it. The fix
/// is a file, so replay of the same binary runs the new code. `fixed-sql`
/// changes the query, which only seeded replay can run.
async fn order(pool: &MySqlPool, sku: &str) -> Result<String, reproit::sqlx::Error> {
    let mut arguments = MySqlArguments::default();
    arguments.add(sku).unwrap();
    let sql = "SELECT COUNT(*) FROM products WHERE sku = ?";
    let count: i64 = query_scalar_with(sql, arguments).fetch_one(pool).await?;
    let sql = if Path::new("fixed-sql").exists() {
        "SELECT price, stock FROM products WHERE sku = ? LIMIT 1"
    } else {
        "SELECT price, stock FROM products WHERE sku = ?"
    };
    let price = if Path::new("fixed").exists() || Path::new("fixed-sql").exists() {
        let (price, _): (BigDecimal, i32) = query_as(sql).bind(sku).fetch_one(pool).await?;
        price.to_string()
    } else {
        let (price, _): (f64, i32) = query_as(sql).bind(sku).fetch_one(pool).await?;
        price.to_string()
    };
    Ok(format!("{count} x {price}"))
}

/// The columns of a customer, as the trial 34 app reads them (decision 304).
const CUSTOMER: &str = "SELECT id, name, email, address FROM customers";

type Customer = (i64, Option<String>, Option<String>, Option<String>);

/// A JSON body, so record masks its `name` and `address` as it masks
/// those columns, also in an answer row (decision 304).
fn customer(found: &Customer) -> Response {
    let body = json!({"id": found.0, "name": found.1, "email": found.2, "address": found.3});
    (StatusCode::OK, axum::Json(body)).into_response()
}

/// A customer, or 404 when no row matches.
fn found(result: Result<Option<Customer>, reproit::sqlx::Error>) -> Response {
    match result {
        Ok(Some(found)) => customer(&found),
        Ok(None) => (StatusCode::NOT_FOUND, "customer not found").into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

/// An insert, then a read by its `last_insert_id`.
async fn new_customer(state: State, RawQuery(query_text): RawQuery) -> Response {
    let query_text = query_text.unwrap_or_default();
    let email = query_text.strip_prefix("email=").unwrap_or_default();
    let sql = "INSERT INTO customers (name, email, address) VALUES (?, ?, ?)";
    let insert = query(sql).bind("New").bind(email.replace("%40", "@"));
    let done = match insert.bind("3 New St").execute(&state.0).await {
        Ok(done) => done,
        Err(error) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response();
        }
    };
    let by_id = format!("{CUSTOMER} WHERE id = ?");
    let read = query_as::<_, Customer>(&by_id).bind(done.last_insert_id());
    found(read.fetch_optional(&state.0).await)
}

async fn get_customer(state: State, Segment(id): Segment<i64>) -> Response {
    let by_id = format!("{CUSTOMER} WHERE id = ?");
    found(query_as(&by_id).bind(id).fetch_optional(&state.0).await)
}

/// The bug: the first customer stands in for any ID. `fixed-legacy` reads
/// by the ID.
async fn legacy_customer(state: State, Segment(id): Segment<i64>) -> Response {
    if Path::new("fixed-legacy").exists() {
        return get_customer(state, Segment(id)).await;
    }
    let first = format!("{CUSTOMER} LIMIT 1");
    match query_as::<_, Customer>(&first).fetch_one(&state.0).await {
        Ok(first) if first.0 == id => customer(&first),
        Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "the fallback record").into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

/// The bug: the search compares the name, finds no one, and fails.
/// `fixed-search` compares the email, which is no unique key.
async fn search_customer(state: State, Segment(email): Segment<String>) -> Response {
    let fixed = Path::new("fixed-search").exists();
    let column = if fixed { "email" } else { "name" };
    let sql = format!("{CUSTOMER} WHERE {column} = ?");
    let answer = found(query_as(&sql).bind(email).fetch_optional(&state.0).await);
    if answer.status() == StatusCode::NOT_FOUND && !fixed {
        return (StatusCode::INTERNAL_SERVER_ERROR, "none").into_response();
    }
    answer
}

type Answer = (StatusCode, String);

fn answer(result: Result<impl ToString, reproit::sqlx::Error>) -> Answer {
    match result {
        Ok(body) => (StatusCode::OK, body.to_string()),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[test]
#[ignore = "the app process of the MySQL round trip"]
fn app() {
    if std::env::var("REPROIT_MODE").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let url = reproit::env::var("MYSQL_URL").unwrap();
        let pool = MySqlPool::connect(&url).await.unwrap();
        raw_sql(MIGRATION).execute(&pool).await.unwrap();
        let router = Router::new()
            .route("/kinds", get(get_kinds))
            .route("/person", get(get_person))
            .route("/signup", get(get_signup))
            .route("/orders/{sku}", get(get_order))
            .route("/customers/new", get(new_customer))
            .route("/customers/{id}", get(get_customer))
            .route("/legacy/customers/{id}", get(legacy_customer))
            .route("/customers/search/{email}", get(search_customer))
            .route("/customers/find/{email}", get(search_customer))
            .with_state(pool)
            .layer(reproit::Layer::new());
        reproit::serve(common::listen().await, router)
            .await
            .unwrap();
    });
}

type State = axum::extract::State<MySqlPool>;

/// A name in a `VARCHAR(20)`, whose mask is longer (decision 296).
async fn get_person(state: State) -> Answer {
    let read = query_as::<_, (String,)>("SELECT name FROM people WHERE id = ?").bind(1);
    answer(read.fetch_one(&state.0).await.map(|(name,)| name))
}

async fn get_kinds(state: State) -> Answer {
    answer(kinds(&state.0).await)
}

async fn get_signup(state: State, RawQuery(query): RawQuery) -> Answer {
    let query = query.unwrap_or_default();
    let email = query.strip_prefix("email=").unwrap_or_default();
    answer(signup(&state.0, &email.replace("%40", "@")).await)
}

async fn get_order(state: State, Segment(sku): Segment<String>) -> Answer {
    answer(order(&state.0, &sku).await)
}

/// Runs `command` with its output in files, so a large output cannot block
/// it, and stops it after `COMMAND_TIME`.
fn run(command: &mut Command) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let (out, err) = (dir.path().join("out"), dir.path().join("err"));
    command.stdin(Stdio::null());
    command.stdout(File::create(&out).unwrap());
    command.stderr(File::create(&err).unwrap());
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + COMMAND_TIME;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{command:?} did not end in {COMMAND_TIME:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
    (status.success(), format!("{}{}", text(&out), text(&err)))
}

/// A MySQL 8 container, removed when the test ends.
struct Mysql {
    name: String,
    port: u16,
}

impl Mysql {
    fn start() -> Mysql {
        // Tests run in parallel in one process, so the PID alone is not unique.
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let at = STARTED.fetch_add(1, Ordering::Relaxed);
        let name = format!("reproit-sqlx-mysql-{}-{at}", std::process::id());
        let (started, out) = run(Command::new("docker").args(common::docker::owned(&[
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "-e",
            "MYSQL_ALLOW_EMPTY_PASSWORD=yes",
            "-e",
            "MYSQL_DATABASE=app",
            "-p",
            "127.0.0.1::3306",
            "mysql:8",
        ])));
        let mut mysql = Mysql { name, port: 0 };
        assert!(started, "docker run: {out}");
        let (_, out) = run(Command::new("docker").args(["port", &mysql.name, "3306/tcp"]));
        let first = out.lines().next().unwrap_or_default();
        mysql.port = first.rsplit(':').next().unwrap().trim().parse().unwrap();
        // The image runs its init scripts on a server with no TCP, then
        // starts it again. A query over TCP passes only after that.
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

impl Mysql {
    /// Runs `sql` in the app database as another session would.
    fn sql(&self, sql: &str) {
        let args = [
            "exec",
            &self.name,
            "mysql",
            "-h127.0.0.1",
            "-uroot",
            "app",
            "-e",
            sql,
        ];
        let (ok, out) = run(Command::new("docker").args(args));
        assert!(ok, "{sql}: {out}");
    }
}

impl Drop for Mysql {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn docker_available() -> bool {
    Command::new("docker")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The CLI of the same build: `target/<profile>/reproit`, in a directory
/// above this test binary.
fn cli() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let name = format!("reproit{}", std::env::consts::EXE_SUFFIX);
    let found = exe
        .ancestors()
        .map(|dir| dir.join(&name))
        .find(|cli| cli.is_file());
    found.expect("build the CLI first: cargo build -p reproit-cli")
}

fn reproit(dir: &Path, args: &[&str]) -> (bool, String) {
    let mut command = Command::new(cli());
    command.args(args).current_dir(dir);
    // The mask key of record, as `reproit init` gives the project one. With
    // no key, each CLI run masks with a new key, so keep masks an answer row
    // with another key than the kept body (decision 304).
    command.env("REPROIT_REDACT_KEY", REDACT_KEY);
    run(command.env("REPROIT_PRIVATE_KEY", &SEAL.1))
}

/// The status of a GET, once the app listens.
fn get_status(port: u16, path: &str) -> u16 {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            stream.set_read_timeout(Some(DEADLINE)).unwrap();
            let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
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

/// A project whose app is this test binary, with one capture for each GET.
fn record(port: u16, gets: &[(&str, u16)]) -> (tempfile::TempDir, Vec<Capture>) {
    record_with(port, gets, gets.len(), &|_| {})
}

/// `record`, which waits for `count` captures and calls `before` with the
/// index of each GET first.
fn record_with(
    port: u16,
    gets: &[(&str, u16)],
    count: usize,
    before: &dyn Fn(usize),
) -> (tempfile::TempDir, Vec<Capture>) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let exe = std::env::current_exe().unwrap();
    // The shell quotes keep the backslashes of a Windows path, and the TOML
    // string needs each backslash doubled.
    let start = format!("'{}' --ignored --exact app --nocapture", exe.display());
    let start = start.replace('\\', "\\\\");
    let config = format!(
        "[app]\nstart = \"{start}\"\n\n[sink]\npublic_key = \"{}\"\n",
        SEAL.0
    );
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let mut app = Command::new(&exe)
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_REDACT_KEY", REDACT_KEY)
        .env(
            "MYSQL_URL",
            format!("mysql://root@{}:{port}/app", common::docker::address()),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let app_port = common::app_port(dir, &mut app);
    for (at, (path, status)) in gets.iter().enumerate() {
        before(at);
        assert_eq!(get_status(app_port, path), *status, "GET {path}");
    }
    let deadline = Instant::now() + DEADLINE;
    let found = loop {
        let found = captures(dir);
        if found.len() >= count {
            break found;
        }
        assert!(Instant::now() < deadline, "{} captures", found.len());
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = app.kill();
    let _ = app.wait();
    (project, found)
}

fn capture<'a>(captures: &'a [Capture], route: &str) -> &'a Capture {
    let found = captures.iter().find(|c| c.target.name == route);
    found.unwrap_or_else(|| panic!("no capture of {route}"))
}

fn body(capture: &Capture) -> Value {
    serde_json::to_value(&capture.expected.body).unwrap()
}

/// The mask that the recording app gives `text`.
fn masked(text: &str) -> String {
    let key = reproit_engine::redact::checked_key(REDACT_KEY.as_bytes()).ok();
    reproit_engine::redact::Redactor::with_key(reproit_record::config::Redact::default(), key)
        .mask(text)
}

/// What record mode gave: each value as the live server sent it, and a
/// default mask for each string that is not plain (decision 244).
fn check_recorded(captures: &[Capture]) {
    let kinds = capture(captures, "GET /kinds");
    assert_eq!(kinds.replayability, Replayability::Complete);
    let expected = json!({
        "id": 1, "ints": [-128, -32_768, -8_388_608, -2_147_483_648_i64, i64::MIN],
        "flag": true, "ratio": 1.5, "share": format!("{:x}", (17.0_f64 / 70.0).to_bits()),
        "price": "12.30",
        "texts": [masked("héllo"), masked("long text"), masked("m l"), masked("a,c")],
        "doc": {"a": [1]},
        "bytes": ["00ff", "deadbeef"], "bits": 0x105, "day": "2024-02-29",
        "at": "2024-01-02 03:04:05.000006", "stamp": "2024-01-02T03:04:05+00:00",
        "span": [838, 59, 58, 1], "yr": 2024, "nothing": null,
    });
    let text = body(kinds)["text"].as_str().unwrap().to_owned();
    let text: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(text, expected);
    let read = kinds
        .target
        .effects
        .iter()
        .find_map(|effect| match &effect.call {
            Call::Database { system, sql, .. } if sql == KINDS_SQL => {
                assert_eq!(*system, System::Mysql);
                Some(&effect.result()["ok"])
            }
            _ => None,
        });
    let read = read.expect("the kinds query");
    assert_eq!(read["fields"].as_array().map(Vec::len), Some(24), "{read}");
    assert_eq!(read["rows"][0]["price"], json!("12.30"));
    assert_eq!(read["rows"][0]["raw"], json!("\\x00ff"), "bytes stay");
    let signup = capture(captures, "GET /signup");
    let text: Value = serde_json::from_str(body(signup)["text"].as_str().unwrap()).unwrap();
    let email = masked("ann@example.com");
    let expected = json!({"rows": 1, "new": true, "email": email,
        "duplicate": true, "number": 1062, "code": "23000"});
    assert_eq!(text, expected);
}

#[test]
fn a_mysql_bug_replays_is_fixed_kept_and_checked() {
    if !docker_available() {
        eprintln!("SKIPPED a_mysql_bug_replays_is_fixed_kept_and_checked: Docker is absent");
        return;
    }
    cli();
    let mysql = Mysql::start();
    // A seeded replay of the signup seeds the `kinds` row, whose `ENUM` and
    // `SET` hold masks, and the person, whose masked name is longer than its
    // VARCHAR(20). Its insert of a masked email is longer than its
    // VARCHAR(40) (decisions 296 and 297). The read of `people` makes its
    // name a known value, which the startup SQL holds too, and each capture
    // still replays strictly (decision 297).
    let signup = "/signup?email=ann%40example.com";
    let gets = [
        ("/kinds", 200),
        ("/person", 200),
        (signup, 200),
        ("/orders/MUG-1", 500),
    ];
    let (project, captures) = record(mysql.port, &gets);
    let dir = project.path();
    check_recorded(&captures);
    let ids = [
        capture(&captures, "GET /kinds"),
        capture(&captures, "GET /person"),
        capture(&captures, "GET /signup"),
    ];
    for id in ids.map(|c| c.id.to_string()) {
        let (ok, out) = reproit(dir, &["check", &id]);
        let strict = out.contains("same") && !out.contains("seeded");
        assert!(ok && strict, "check {id}: {out}");
    }
    let failure = capture(&captures, "GET /orders/{sku}");
    assert_eq!(failure.label, Label::Failure);
    let failure = failure.id.to_string();
    let (_, out) = reproit(dir, &[&failure]);
    println!("replay before the fix: {}", out.trim());
    assert!(out.contains("still_fails"), "{out}");
    std::fs::write(dir.join("fixed"), "").unwrap();
    let (_, out) = reproit(dir, &[&failure]);
    println!("replay after the fix: {}", out.trim());
    assert!(
        out.contains("fixed") && !out.contains("still_fails"),
        "{out}"
    );
    let (kept, out) = reproit(dir, &["keep", &failure]);
    println!("keep: {}", out.trim());
    assert!(kept, "{out}");
    let (checked, out) = reproit(dir, &["check"]);
    println!("check: {}", out.trim());
    assert!(checked && out.contains("ok   fixed"), "{out}");
    // Seeded replay: the order still fails in a new MySQL before the fix,
    // and a fix that changes the query is fixed there and kept.
    std::fs::remove_file(dir.join("fixed")).unwrap();
    let (_, out) = reproit(dir, &["check", "--seeded", &failure]);
    println!("check --seeded before the fix: {}", out.trim());
    assert!(out.contains("still_fails (seeded)"), "{out}");
    std::fs::write(dir.join("fixed-sql"), "").unwrap();
    for args in [&["check"][..], &["keep", &failure], &["check"]] {
        let (ok, out) = reproit(dir, args);
        println!("{}: {}", args.join(" "), out.trim());
        assert!(ok, "reproit {args:?}: {out}");
        assert!(args[0] == "keep" || out.contains("fixed (seeded)"), "{out}");
    }
    // A read by a UNIQUE column of the seeded schema reads at most the row
    // that the capture made, so seeded replay proves it with no answer.
    std::fs::write(dir.join("fixed-email"), "").unwrap();
    let signup = capture(&captures, "GET /signup").id.to_string();
    let (ok, out) = reproit(dir, &["check", &signup]);
    println!("check of the signup read by email: {}", out.trim());
    assert!(
        ok && out.contains("same (seeded)") && !out.contains("answered"),
        "{out}"
    );
}

/// Decision 304, trial 34. Another session inserts a customer between two
/// creates, so a seeded replay of the second create gets another ID, and its
/// read by that ID reads a row that the replay made. A lookup of customer
/// 999 found no row after the first create, so the fixed legacy lookup of
/// 999 is proven with no answer. The fixed email search finds no row in the
/// seeded database, and its answer file says that no row matches. Kept as
/// it is, or with the row that production had, each search is fixed.
#[test]
fn seeded_reads_of_rows_the_capture_never_read_are_proven_or_answered() {
    if !docker_available() {
        eprintln!("SKIPPED seeded_reads_of_rows_the_capture_never_read: Docker is absent");
        return;
    }
    cli();
    let mysql = Mysql::start();
    let gets = [
        ("/customers/new?email=ann2%40example.com", 200),
        ("/customers/999", 404),
        ("/customers/new?email=bo%40example.com", 200),
        ("/legacy/customers/999", 500),
        ("/customers/search/dee%40example.com", 500),
        ("/customers/find/eve%40example.com", 500),
    ];
    let outside = "INSERT INTO customers (name, email, address) \
        VALUES ('Dee', 'dee@example.com', '2 Side St')";
    // The second create takes the code path of the first, and record
    // records one success for each path, so it makes no capture.
    let (project, captures) = record_with(mysql.port, &gets, gets.len() - 1, &|at| {
        if at == 1 {
            mysql.sql(outside);
        }
    });
    let dir = project.path();
    let legacy = capture(&captures, "GET /legacy/customers/{id}")
        .id
        .to_string();
    let (_, out) = reproit(dir, &[&legacy]);
    assert!(out.contains("still_fails"), "{out}");
    std::fs::write(dir.join("fixed-legacy"), "").unwrap();
    let (_, out) = reproit(dir, &[&legacy]);
    assert!(
        out.contains("fixed (seeded)") && !out.contains("answered"),
        "{out}"
    );
    let (kept, out) = reproit(dir, &["keep", &legacy]);
    assert!(kept, "{out}");
    // A fix proves nothing until replay of the code with the bug fails.
    for route in [
        "GET /customers/search/{email}",
        "GET /customers/find/{email}",
    ] {
        let id = capture(&captures, route).id.to_string();
        let (_, out) = reproit(dir, &[&id]);
        assert!(out.contains("still_fails"), "{out}");
    }
    // Two routes, so the two failures are not one group.
    let search = capture(&captures, "GET /customers/search/{email}")
        .id
        .to_string();
    let find = capture(&captures, "GET /customers/find/{email}")
        .id
        .to_string();
    std::fs::write(dir.join("fixed-search"), "").unwrap();
    // The fixed search of Dee is in the prefix of Eve's capture, so that
    // capture stops at it first.
    answer_searches(dir, &search, 1);
    answer_searches(dir, &find, 2);
    let (checked, out) = reproit(dir, &["check"]);
    println!("check: {}", out.trim());
    assert!(
        checked && out.contains("fixed (seeded, 1 answered call"),
        "{out}"
    );
}

/// The fixed capture stops at each of its `stops` searches, with a file that
/// says that no row matches and an example row. Production had Dee, so each
/// search for her gets her row from the example, and the find of Eve stays
/// empty. The answered capture is fixed and kept.
fn answer_searches(dir: &Path, id: &str, stops: usize) {
    let mut args = vec![id.to_owned()];
    for _ in 0..stops {
        let replay = [
            &["--json"][..],
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        ];
        let (_, out) = reproit(dir, &replay.concat());
        let stopped = serde_json::Deserializer::from_str(&out)
            .into_iter::<Value>()
            .next();
        let stopped = stopped
            .and_then(Result::ok)
            .unwrap_or_else(|| panic!("{out}"));
        assert_eq!(stopped["verdict"], "incomplete", "{stopped}");
        let stop = &stopped["stopped_at"];
        let says = "this file says no row of customers matches. If production had one";
        assert!(stop["answer"].as_str().unwrap().contains(says), "{stop}");
        let key = stop["call_key"].as_str().unwrap();
        let path = dir.join(format!(
            ".reproit/answers/{id}/{}.json",
            key.replace(':', "-")
        ));
        let mut answer: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(answer["ok"]["rows"], json!([]), "{answer}");
        let example = answer["ok"]["example"].clone();
        assert!(
            example["email"].as_str().unwrap().starts_with("redacted-"),
            "{example}"
        );
        if stop["operation"]
            .as_str()
            .unwrap()
            .contains("/customers/search/")
        {
            let dee = json!({"id": 3, "name": "Dee", "email": example["email"],
                "address": "2 Side St"});
            answer["ok"]["rows"] = json!([dee]);
            std::fs::write(&path, answer.to_string()).unwrap();
        }
        args.extend(["--answer".into(), key.into(), path.display().to_string()]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (_, out) = reproit(dir, &args);
    let answered = format!("fixed (seeded, {stops} answered call");
    assert!(out.contains(&answered), "{out}");
    let (kept, out) = reproit(dir, &[&["keep"][..], &args].concat());
    assert!(kept, "{out}");
}
