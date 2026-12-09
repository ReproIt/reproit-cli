//! Trial 20 (decisions 240 and 241): a request waits for a query on a locked
//! table, a second one waits for the only pool connection in `begin`, and the
//! process is killed. The next start makes crash captures in which the query
//! and the BEGIN are pending, not missing. `fix` gives `still_fails` for the
//! app that still waits, `fixed (seeded)` for a fix that sets a lock timeout,
//! and `fixed` for a fix that adds a query timeout. `keep` and `check` pass.
//! Trial 22 (decision 253): an insert waits for a MySQL table lock, and the
//! process is killed. Seeded replay holds the insert on a lock of its own, so
//! `fix --seeded` gives `still_fails (seeded)` for the app that still waits,
//! and a fix that sets `lock_wait_timeout` gives `fixed (seeded)`.
//! Trials 24 and 26 (decision 269): a fix that sets a statement timeout and
//! answers 503 gives `different_failure`, `keep --expect-failure` pins the
//! 503, and `check` passes until the fix is reverted.
//! Decision 265: a Redis `GET` waits for a server that never answers it, and
//! the process is killed. `fix` gives `still_fails` for the app with no
//! response timeout, and `fixed` for a fix that sets one.
//! The email in the path and in the query parameter is in no journal record,
//! no capture, and no output of `bugs`, `fix`, `keep`, or `check`, also when
//! a capture holds it raw and replay stops at a call that sends it.
//!
//! Trial 25 (decision 266): a transaction calls a partner, the journal of
//! the killed process ends after the BEGIN, and replay ends there as the
//! crash. An answer cannot fill in the call past that end. A fix that moves
//! the partner call before the transaction gives `fixed (seeded)` with its
//! answer, and `keep` and `check` pass.
//!
//! Trial 21 (decision 255): the app logs with `tracing` and reads the clock
//! at startup and in GET /health, and a next start that cannot open the old
//! journal key makes a sealed crash object, which fixes and keeps the same.
//!
//! The test binary is also the app: `app` is an ignored test that runs only
//! when `REPROIT_MODE` is set. The CLI binary must be built
//! (`cargo build -p reproit-cli`). Postgres comes from
//! `REPROIT_TEST_POSTGRES_URL` (a user that can create a database), else
//! from Docker. Without both the test is skipped. MySQL comes from
//! `REPROIT_TEST_MYSQL_URL` (a user that can create a database), else from
//! Docker (`mysql:8.4`).

use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::Path as Segment;
use axum::http::StatusCode;
use axum::routing::get;
use reproit::sqlx::{
    MySqlPool, MySqlPoolOptions, PgPool, PgPoolOptions, query, query_scalar, raw_sql,
};
use reproit_engine::journal::seal::JournalKey;
use reproit_record::{Capture, decode_capture};
use sqlx::{Connection, Executor, MySqlConnection, PgConnection};
use tracing_subscriber::layer::SubscriberExt as _;

mod common;

static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

const DEADLINE: Duration = Duration::from_secs(30);
const COMMAND_TIME: Duration = Duration::from_secs(300);
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";
/// The same journal key in both runs, so the test reads the journal and the
/// next start opens it.
const JOURNAL_KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";
/// The address that trial 20 found in clear, at a reserved test domain
/// (decision 241). The migration seeds it as a constant in its SQL text.
const EMAIL: &str = "capture.20@example.invalid";
const MIGRATION: &str = "CREATE TABLE IF NOT EXISTS customers (id int8 PRIMARY KEY, \
                         email text NOT NULL); INSERT INTO customers VALUES (1, \
                         'capture.20@example.invalid') ON CONFLICT DO NOTHING;";
const SQL: &str = "SELECT id FROM customers WHERE email = $1";
const BUSY: (StatusCode, &str) = (StatusCode::LOCKED, "busy, try again");
const MYSQL_MIGRATION: &str = "CREATE TABLE IF NOT EXISTS customers (id BIGINT AUTO_INCREMENT \
                               PRIMARY KEY, email VARCHAR(100) NOT NULL);";
const MYSQL_INSERT: &str = "INSERT INTO customers (email) VALUES (?)";

/// Waits for the row. The fix in `fixed` gives up after one second, and the
/// fix in `lock-timeout` asks Postgres to give up, so a locked table answers
/// 423 and the process lives. The fix in `statement-timeout` answers 503.
async fn by_email(
    axum::extract::State(pool): axum::extract::State<PgPool>,
    Segment(email): Segment<String>,
) -> (StatusCode, String) {
    let timeout = if Path::new("lock-timeout").exists() {
        Some(("lock_timeout", "lock timeout", BUSY.0))
    } else if Path::new("statement-timeout").exists() {
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        Some(("statement_timeout", "statement timeout", unavailable))
    } else {
        None
    };
    let found = if let Some((setting, error_text, status)) = timeout {
        let mut connection = pool.acquire().await.unwrap();
        let set = format!("SET {setting} = '1s'");
        query(&set).execute(&mut *connection).await.unwrap();
        let found = query_scalar::<_, i64>(SQL).bind(email);
        match found.fetch_one(&mut *connection).await {
            Err(error) if error.to_string().contains(error_text) => {
                return (status, BUSY.1.into());
            }
            found => found,
        }
    } else if Path::new("fixed").exists() {
        let query = query_scalar::<_, i64>(SQL).bind(email).fetch_one(&pool);
        match reproit::time::timeout(Duration::from_secs(1), query).await {
            Ok(found) => found,
            Err(_) => return (BUSY.0, BUSY.1.into()),
        }
    } else {
        query_scalar::<_, i64>(SQL)
            .bind(email)
            .fetch_one(&pool)
            .await
    };
    match found {
        Ok(id) => (StatusCode::OK, id.to_string()),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// Reads the clock and logs it, as a health check with a timestamp does.
async fn health() -> &'static str {
    tracing::info!(at = ?reproit::time::now(), "health");
    "ok"
}

/// Waits in `begin` for the only connection of the pool, which `by_email`
/// holds while the table is locked.
async fn count(axum::extract::State(pool): axum::extract::State<PgPool>) -> String {
    let mut transaction = pool.begin().await.unwrap();
    let count = query_scalar::<_, i64>("SELECT count(*) FROM customers");
    count
        .fetch_one(&mut *transaction)
        .await
        .unwrap()
        .to_string()
}

/// The partner of `enrich`, read at startup.
static PARTNER: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Trial 25: adds a customer in a transaction that calls a partner. The fix
/// in `moved` calls the partner before the transaction.
async fn enrich(
    axum::extract::State(pool): axum::extract::State<PgPool>,
    Segment(email): Segment<String>,
) -> (StatusCode, String) {
    let partner = reproit::http::Client::new();
    let call = || partner.get(PARTNER.get().unwrap()).send();
    if Path::new("moved").exists() {
        let _ = call().await;
    }
    let mut transaction = pool.begin().await.unwrap();
    let insert = query("INSERT INTO customers VALUES (2, $1)").bind(email);
    insert.execute(&mut *transaction).await.unwrap();
    if !Path::new("moved").exists() {
        let _ = call().await;
    }
    transaction.commit().await.unwrap();
    (StatusCode::CREATED, "added".into())
}

async fn postgres_router() -> Router {
    let url = reproit::env::var("PG_URL").unwrap();
    PARTNER.get_or_init(|| reproit::env::var("PARTNER_URL").unwrap_or_default());
    let pool = PgPoolOptions::new().max_connections(1);
    let pool = pool.connect(&url).await.unwrap();
    raw_sql(MIGRATION).execute(&pool).await.unwrap();
    tracing::info!(at = ?reproit::time::now(), "starting");
    Router::new()
        .route("/customers/by-email/{email}", get(by_email))
        .route("/customers/count", get(count))
        .route("/customers/enrich/{email}", get(enrich))
        .with_state(pool)
        .layer(tower_http::trace::TraceLayer::new_for_http())
}

/// Trial 22: adds a customer. The fix in `lock-timeout` asks MySQL to give up
/// waiting for a table lock after one second, so a locked table answers 423.
async fn add(
    axum::extract::State(pool): axum::extract::State<MySqlPool>,
    Segment(email): Segment<String>,
) -> (StatusCode, String) {
    let mut connection = pool.acquire().await.unwrap();
    if Path::new("lock-timeout").exists() {
        let set = query("SET SESSION lock_wait_timeout = 1");
        set.execute(&mut *connection).await.unwrap();
    }
    let added = query(MYSQL_INSERT).bind(email);
    match added.execute(&mut *connection).await {
        Ok(done) => (StatusCode::OK, done.last_insert_id().to_string()),
        Err(error) if error.to_string().contains("Lock wait timeout") => (BUSY.0, BUSY.1.into()),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// Trial 34 (decision 303): adds a customer in a transaction. The fix in
/// `innodb-timeout` asks MySQL to end a row lock wait after one second, and
/// answers 503.
async fn add_in_transaction(
    axum::extract::State(pool): axum::extract::State<MySqlPool>,
    Segment(email): Segment<String>,
) -> (StatusCode, String) {
    let mut transaction = pool.begin().await.unwrap();
    if Path::new("innodb-timeout").exists() {
        let set = query("SET SESSION innodb_lock_wait_timeout = 1");
        set.execute(&mut *transaction).await.unwrap();
    }
    let added = query(MYSQL_INSERT).bind(email);
    match added.execute(&mut *transaction).await {
        Ok(done) => {
            transaction.commit().await.unwrap();
            (StatusCode::OK, done.last_insert_id().to_string())
        }
        Err(error) if error.number() == Some(1205) => {
            (StatusCode::SERVICE_UNAVAILABLE, BUSY.1.into())
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn mysql_router(url: &str) -> Router {
    let pool = MySqlPoolOptions::new().max_connections(1);
    let pool = pool.connect(url).await.unwrap();
    raw_sql(MYSQL_MIGRATION).execute(&pool).await.unwrap();
    Router::new()
        .route("/customers/add/{email}", get(add))
        .route("/customers/tx/{email}", get(add_in_transaction))
        .with_state(pool)
}

/// Reads a key. The fix in `fixed` sets a response timeout on the
/// connection, so a Redis that never answers gives 423.
async fn cached(
    axum::extract::State(mut redis): axum::extract::State<reproit::redis::Connection>,
    Segment(key): Segment<String>,
) -> (StatusCode, String) {
    let mut get = reproit::redis::cmd("GET");
    match get.arg(key).query::<Option<String>>(&mut redis).await {
        Ok(value) => (StatusCode::OK, value.unwrap_or_default()),
        Err(error) => (BUSY.0, error.to_string()),
    }
}

async fn redis_router(url: &str) -> Router {
    let client = reproit::redis::Client::open(url).unwrap();
    let connection = if Path::new("fixed").exists() {
        let config = redis::AsyncConnectionConfig::new();
        let config = config.set_response_timeout(Some(Duration::from_millis(500)));
        client
            .get_multiplexed_async_connection_with_config(&config)
            .await
    } else {
        client.connection_with_timeout(None).await
    };
    Router::new()
        .route("/cache/{key}", get(cached))
        .with_state(connection.unwrap())
}

#[test]
#[ignore = "the app process of the crash test"]
fn app() {
    if std::env::var("REPROIT_MODE").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::sink))
        .with(reproit::log::Layer);
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let router = match (
            reproit::env::var("MYSQL_URL"),
            reproit::env::var("REDIS_URL"),
        ) {
            (Ok(url), _) => mysql_router(&url).await,
            (_, Ok(url)) => redis_router(&url).await,
            _ => postgres_router().await,
        };
        let router = router
            .route("/health", get(health))
            .layer(reproit::Layer::new());
        reproit::serve(common::listen().await, router)
            .await
            .unwrap();
    });
}

/// Runs `command` with its output in files, and stops it after `COMMAND_TIME`.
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

/// The tests of this binary run at the same time: each gets its own server name.
static NEXT_SERVER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A Postgres database for this test, dropped when the test ends: a new
/// database on the shared server, or a container.
enum Server {
    Shared { admin: String, database: String },
    Container(String),
}

impl Server {
    fn start() -> Option<(Server, String)> {
        if let Ok(admin) = std::env::var("REPROIT_TEST_POSTGRES_URL") {
            let n = NEXT_SERVER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let database = format!("reproit_crash_{}_{n}", std::process::id());
            block_on(async {
                let mut connection = PgConnection::connect(&admin).await.unwrap();
                let create = format!("CREATE DATABASE {database}");
                connection.execute(create.as_str()).await.unwrap();
            });
            let (base, _) = admin.rsplit_once('/').unwrap();
            let url = format!("{base}/{database}");
            return Some((Server::Shared { admin, database }, url));
        }
        // A machine with no docker program skips, as one with no daemon does.
        let mut info = Command::new("docker");
        info.arg("info").stdout(Stdio::null()).stderr(Stdio::null());
        let docker = info.status().is_ok_and(|status| status.success());
        if !docker {
            return None;
        }
        let n = NEXT_SERVER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("reproit-crash-pending-{}-{n}", std::process::id());
        let args = [
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "-p",
            "127.0.0.1::5432",
        ];
        let env = ["-e", "POSTGRES_PASSWORD=test", "postgres:17"];
        let (started, out) = run(Command::new("docker")
            .args(common::docker::owned(&args))
            .args(env));
        assert!(started, "docker run: {out}");
        let (_, out) = run(Command::new("docker").args(["port", &name, "5432"]));
        let port = out
            .lines()
            .next()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .trim();
        let url = format!("postgres://postgres:test@127.0.0.1:{port}/postgres");
        let deadline = Instant::now() + Duration::from_secs(120);
        while !block_on(async { PgConnection::connect(&url).await.is_ok() }) {
            assert!(Instant::now() < deadline, "postgres did not start");
            std::thread::sleep(Duration::from_millis(250));
        }
        Some((Server::Container(name), url))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        match self {
            Server::Shared { admin, database } => block_on(async {
                let mut connection = PgConnection::connect(admin).await.unwrap();
                let drop = format!("DROP DATABASE {database} WITH (FORCE)");
                let _ = connection.execute(drop.as_str()).await;
            }),
            Server::Container(name) => {
                let _ = run(Command::new("docker").args(["rm", "-f", "-v", name]));
            }
        }
    }
}

/// One runtime for the whole test: a connection lives in the runtime that
/// made it, so the lock connection needs the same one in every call.
static RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> = std::sync::LazyLock::new(|| {
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all().worker_threads(2).build().unwrap()
});

fn block_on<T>(future: impl Future<Output = T>) -> T {
    RUNTIME.block_on(future)
}

/// A child process that is killed when the test ends, also on a panic.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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

/// Runs the CLI, and checks that its output holds no raw email.
fn reproit(dir: &Path, args: &[&str]) -> (bool, String) {
    let mut command = Command::new(cli());
    command.args(args).current_dir(dir);
    let (ok, out) = run(command.env("REPROIT_PRIVATE_KEY", &SEAL.1));
    println!("reproit {}: {}", args.join(" "), out.trim());
    assert!(
        !out.contains(EMAIL),
        "reproit {args:?} printed the email: {out}"
    );
    (ok, out)
}

/// Sends a GET and returns the stream, so a request can wait.
fn send(port: u16, path: &str) -> TcpStream {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            return stream;
        }
        assert!(Instant::now() < deadline, "the app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn fetch(port: u16, path: &str) -> String {
    let mut response = String::new();
    let _ = send(port, path).read_to_string(&mut response);
    response
}

/// `database` is the variable of the database URL (`PG_URL` or `MYSQL_URL`) and its value.
/// Returns the app once it listens, and its port.
fn start_app(dir: &Path, database: (&str, &str), journal_key: &str) -> (Killed, u16) {
    start_app_with(dir, &[database], journal_key)
}

/// Returns the app once it listens, and its port.
fn start_app_with(dir: &Path, env: &[(&str, &str)], journal_key: &str) -> (Killed, u16) {
    let exe = std::env::current_exe().unwrap();
    let child = Command::new(&exe)
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_REDACT_KEY", REDACT_KEY)
        .env("REPROIT_JOURNAL_KEY", journal_key)
        .env("REPROIT_JOURNAL_DIR", dir.join("journal"))
        .envs(env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut app = Killed(child);
    let port = common::app_port(dir, &mut app.0);
    (app, port)
}

/// Each stored object opened, with its ID.
fn stored(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&SEAL.1)).unwrap();
    let entries = std::fs::read_dir(dir.join(".reproit/captures")).into_iter();
    let paths = entries.flatten().map(|entry| entry.unwrap().path());
    let json = paths.filter(|path| path.extension().is_some_and(|ext| ext == "json"));
    let open = |path: PathBuf| {
        let id = path.file_stem().unwrap().to_string_lossy().into_owned();
        (id, opener.open(&std::fs::read(path).unwrap()).unwrap())
    };
    json.map(open).collect()
}

const SEALED: &[u8] = br#"{"sealed_crash":"#;

/// The stored captures. A sealed crash object is not one: only the CLI opens it.
fn captures(dir: &Path) -> Vec<Capture> {
    let plain = stored(dir)
        .into_iter()
        .filter(|(_, b)| !b.starts_with(SEALED));
    plain.map(|(_, b)| decode_capture(&b).unwrap()).collect()
}

/// The text of every record in the journal of the killed process.
fn journal_text(dir: &Path) -> String {
    let key = JournalKey::parse(JOURNAL_KEY).unwrap();
    let entries = std::fs::read_dir(dir.join("journal")).unwrap().flatten();
    let journal = entries
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "journal"));
    let bytes = std::fs::read(journal.expect("no journal")).unwrap();
    reproit_engine::journal::record_texts(&bytes, &key)
        .unwrap()
        .join("\n")
}

/// Records the crash: the query waits for the lock, the count waits for the
/// pool, the app is killed, and the next start with `next_key` makes the
/// captures. Returns when `made` finds them.
fn record_crash<T>(dir: &Path, url: &str, next_key: &str, made: impl Fn() -> Option<T>) -> T {
    let (mut app, port) = start_app(dir, ("PG_URL", url), JOURNAL_KEY);
    assert!(fetch(port, "/health").contains("ok"));
    let mut lock = block_on(PgConnection::connect(url)).unwrap();
    block_on(lock.execute("BEGIN; LOCK TABLE customers IN ACCESS EXCLUSIVE MODE")).unwrap();
    let _waiting = send(port, &format!("/customers/by-email/{EMAIL}"));
    let waits = "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'";
    let deadline = Instant::now() + DEADLINE;
    while block_on(sqlx::query_scalar::<_, i64>(waits).fetch_one(&mut lock)).unwrap() == 0 {
        assert!(
            Instant::now() < deadline,
            "the query never waited for the lock"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let _counting = send(port, "/customers/count");
    std::thread::sleep(Duration::from_millis(1_500));
    app.0.kill().unwrap();
    app.0.wait().unwrap();
    block_on(lock.execute("ROLLBACK")).unwrap();
    let journal = journal_text(dir);
    assert!(journal.contains(r#""t":"pending""#), "{journal}");
    assert!(!journal.contains(EMAIL), "a journal record holds the email");
    let _next = start_app(dir, ("PG_URL", url), next_key);
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(found) = made() {
            break found;
        }
        assert!(Instant::now() < deadline, "no crash captures");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The crash captures of GET /customers/by-email and GET /customers/count.
fn both_crashes(dir: &Path) -> Option<(Capture, Capture)> {
    let crashes = captures(dir).into_iter().filter(|c| c.crash.is_some());
    let (mut by_email, mut count) = (None, None);
    for crash in crashes {
        match crash.target.name.as_str() {
            "GET /customers/count" => count = Some(crash),
            _ => by_email = Some(crash),
        }
    }
    by_email.zip(count)
}

/// A project whose app is this test binary, with its sink key.
fn project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let start = format!("'{}' --ignored --exact app --nocapture", exe.display());
    let config = format!(
        "[app]\nstart = \"{}\"\n\n[sink]\npublic_key = \"{}\"\n",
        start.replace('\\', "\\\\"),
        SEAL.0
    );
    std::fs::write(project.path().join("reproit.toml"), config).unwrap();
    project
}

/// GET /health read the clock in the prefix, and the fix replays it: `fixed`,
/// then `keep` and `check` pass.
fn fix_keep_check(dir: &Path, id: &str) {
    std::fs::write(dir.join("fixed"), "").unwrap();
    assert_eq!(
        verdict(dir, &["--json", "fix", id, "--no-sandbox"]),
        "fixed"
    );
    reproit(dir, &["fix", id, "--no-sandbox"]);
    let (kept, out) = reproit(dir, &["keep", id, "--no-sandbox"]);
    assert!(kept, "{out}");
    for args in [
        &["check", "--no-sandbox"][..],
        &["--json", "check", "--no-sandbox"],
    ] {
        let (checked, out) = reproit(dir, args);
        assert!(checked, "{out}");
    }
}

/// Writes the crash as a kept check from before decision 241: the email is
/// raw in its path, and its query is a recorded read of another address.
fn raw_kept_check(dir: &Path, crash: &Capture) -> String {
    let mut old = crash.clone();
    let id = crash.id.as_str();
    let last = if id.ends_with('0') { "1" } else { "0" };
    old.id = format!("{}{last}", &id[..id.len() - 1]).try_into().unwrap();
    if let reproit_record::Input::Http { path, .. } = &mut old.target.input {
        *path = format!("/customers/by-email/{EMAIL}");
    }
    let query = &mut old.target.effects[0];
    query.call = reproit_record::Call::Database {
        system: reproit_record::System::Postgres,
        sql: SQL.into(),
        params: vec![serde_json::json!("other@example.invalid")],
    };
    query.call_key = query.call.key();
    query.end = reproit_record::End::Result {
        result: serde_json::Value::Null,
    };
    let kept = dir.join("reproit/kept");
    std::fs::create_dir_all(&kept).unwrap();
    let json = serde_json::to_vec_pretty(&old).unwrap();
    std::fs::write(kept.join(format!("{}.json", old.id)), json).unwrap();
    old.id.to_string()
}

/// The effect that was pending at the crash, and how long it had waited.
fn pending(capture: &Capture) -> (&reproit_record::Call, u64) {
    let effects = &capture.target.effects;
    let pending = effects.iter().find_map(|e| Some((&e.call, e.waited_ms()?)));
    pending.unwrap_or_else(|| panic!("no pending call in {}", capture.target.name))
}

fn verdict(dir: &Path, args: &[&str]) -> String {
    let (_, out) = reproit(dir, args);
    let object = out.find('{').zip(out.rfind('}')).map(|(a, b)| &out[a..=b]);
    let json: serde_json::Value =
        serde_json::from_str(object.unwrap_or_default()).unwrap_or_default();
    let label = json["verdict"].as_str().unwrap_or_else(|| panic!("{out}"));
    format!(
        "{label}{}",
        if json["seeded"] == true {
            " (seeded)"
        } else {
            ""
        }
    )
}

#[test]
fn a_query_pending_at_a_kill_replays_as_the_crash_and_a_timeout_fixes_it() {
    let Some((_server, url)) = Server::start() else {
        eprintln!("skipped: no REPROIT_TEST_POSTGRES_URL and no Docker");
        return;
    };
    let project = project();
    let dir = project.path();
    let (crash, count) = record_crash(dir, &url, JOURNAL_KEY, || both_crashes(dir));
    let health = crash.prefix.iter().find(|op| op.name == "GET /health");
    let clock = |e: &reproit_record::Effect| matches!(e.call, reproit_record::Call::Clock { .. });
    assert!(
        health.is_some_and(|op| op.effects.iter().any(clock)),
        "{:?}",
        crash.prefix
    );
    let text = serde_json::to_string(&(&crash, &count)).unwrap();
    assert!(!text.contains(EMAIL), "a capture holds the email: {text}");
    let (call, waited) = pending(&crash);
    assert!(waited >= 1_000, "pending for {waited} ms: {call:?}");
    let complete = reproit_record::Replayability::Complete;
    assert_eq!(crash.replayability, complete, "pending is not incomplete");
    let (call, _) = pending(&count);
    assert!(
        matches!(call.statement(), Some((_, "BEGIN", _))),
        "{call:?}"
    );
    let id = crash.id.to_string();
    for args in [
        &["bugs"][..],
        &["bugs", "--captures"],
        &["--json", "bugs", "--captures"],
    ] {
        let (_, bugs) = reproit(dir, args);
        assert!(bugs.contains(&crash.target.name), "{bugs}");
    }
    let fix = |id: &str| verdict(dir, &["--json", "fix", id, "--no-sandbox"]);
    assert_eq!(fix(&id), "still_fails");
    assert_eq!(fix(count.id.as_str()), "still_fails");
    // Seeded replay is Unix only (decision 97). Windows names it.
    if cfg!(windows) {
        std::fs::write(dir.join("lock-timeout"), "").unwrap();
        assert_eq!(fix(&id), "unsupported (seeded)");
        std::fs::remove_file(dir.join("lock-timeout")).unwrap();
    } else {
        std::fs::write(dir.join("lock-timeout"), "").unwrap();
        assert_eq!(fix(&id), "fixed (seeded)");
        std::fs::remove_file(dir.join("lock-timeout")).unwrap();
        // A kept check made before decision 241 holds the email raw. With no
        // pending call, seeded replay stops at the query that sends it, as in
        // trial 20, and the output masks the email.
        let old = raw_kept_check(dir, &crash);
        for args in [&["fix", &old][..], &["--json", "fix", &old], &["check"]] {
            let (_, out) = reproit(dir, &[args, &["--no-sandbox"]].concat());
            assert!(out.contains("incomplete"), "{out}");
        }
        std::fs::remove_file(dir.join(format!("reproit/kept/{old}.json"))).unwrap();
    }
    fix_keep_check(dir, &id);
}

/// Trials 24 and 26 (decision 269): the right fix of a request killed while
/// it waited for a lock sets a statement timeout and answers 503, a failure
/// other than the crash. `keep --expect-failure` refuses it until the code
/// with the bug gave `still_fails`, and never pins the crash itself. Then
/// `check` passes while replay gives the 503, and fails when the fix is
/// reverted.
#[test]
fn a_lock_wait_crash_fixed_with_a_503_is_kept_as_an_expected_failure() {
    // The new SET runs in seeded replay, which is Unix only (decision 97).
    if cfg!(windows) {
        return;
    }
    let Some((_server, url)) = Server::start() else {
        eprintln!("skipped: no REPROIT_TEST_POSTGRES_URL and no Docker");
        return;
    };
    let project = project();
    let dir = project.path();
    let (crash, _) = record_crash(dir, &url, JOURNAL_KEY, || both_crashes(dir));
    let id = crash.id.to_string();
    let keep = || reproit(dir, &["keep", &id, "--expect-failure", "--no-sandbox"]);
    let fix = || reproit(dir, &["fix", &id, "--no-sandbox"]).1;
    let fixed = dir.join("statement-timeout");
    std::fs::write(&fixed, "").unwrap();
    let rule = "--expect-failure keeps only a different_failure response";
    let (kept, out) = keep();
    assert!(!kept && out.contains("different_failure (seeded)"), "{out}");
    assert!(out.contains(rule), "{out}");
    assert!(!fix().contains("--expect-failure"), "a hint with no proof");
    std::fs::remove_file(&fixed).unwrap();
    assert!(fix().contains("still_fails (recorded)"));
    let (kept, out) = keep();
    assert!(!kept && out.contains("replay gives still_fails"), "{out}");
    std::fs::write(&fixed, "").unwrap();
    let hint = format!("reproit keep {id} --no-sandbox --expect-failure");
    let out = fix();
    assert!(out.contains("different_failure (seeded)"), "{out}");
    assert!(out.contains(&hint), "{out}");
    let (kept, out) = keep();
    let pinned = "fixed (expected failure: status 503, seeded)";
    assert!(kept && out.contains(pinned), "{out}");
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    assert!(checked && out.contains(pinned), "{out}");
    let (checked, out) = reproit(dir, &["--json", "check", "--no-sandbox"]);
    assert!(checked, "{out}");
    let array = &out[out.find('[').unwrap()..=out.rfind(']').unwrap()];
    let results: serde_json::Value = serde_json::from_str(array).unwrap();
    assert_eq!(results[0]["verdict"], "fixed", "{out}");
    assert_eq!(results[0]["expected"], "failure: status 503", "{out}");
    std::fs::remove_file(&fixed).unwrap();
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    assert!(!checked && out.contains("FAIL still_fails"), "{out}");
}

/// Trial 27c (decision 282): the unchanged app gives `still_fails` after the
/// recorded wait, and the detail names the next step: bound the wait, then
/// keep the new result with `keep --expect <status>`. That fix and keep pass.
#[test]
fn a_lock_wait_crash_names_its_fix_and_keep_expect_holds_it() {
    // The new SET runs in seeded replay, which is Unix only (decision 97).
    if cfg!(windows) {
        return;
    }
    let Some((_server, url)) = Server::start() else {
        eprintln!("skipped: no REPROIT_TEST_POSTGRES_URL and no Docker");
        return;
    };
    let project = project();
    let dir = project.path();
    let (crash, _) = record_crash(dir, &url, JOURNAL_KEY, || both_crashes(dir));
    let id = crash.id.to_string();
    let out = reproit(dir, &["fix", &id, "--no-sandbox"]).1;
    assert!(out.contains("still_fails (recorded)"), "{out}");
    let next = format!(
        "a fix bounds this wait (a timeout on the call or on the database server). Then \
         keep it: reproit keep {id} --no-sandbox --expect <status>"
    );
    assert!(out.contains(&next), "{out}");
    std::fs::write(dir.join("statement-timeout"), "").unwrap();
    let keep = ["keep", &id, "--expect", "503", "--no-sandbox"];
    let (kept, out) = reproit(dir, &keep);
    // A `fixed` with a bug stores its outcome as `kept` (decision 281).
    let held = "fixed (expected failure: status 503, seeded)";
    assert!(kept && out.contains(held), "{out}");
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    assert!(checked && out.contains(held), "{out}");
}

/// Trial 21: a next start with a new journal key makes a sealed crash object
/// (decision 176), and the CLI replays its prefix as it does a capture's.
#[test]
fn a_sealed_crash_object_replays_its_prefix_and_a_timeout_fixes_it() {
    let Some((_server, url)) = Server::start() else {
        eprintln!("skipped: no REPROIT_TEST_POSTGRES_URL and no Docker");
        return;
    };
    let project = project();
    let dir = project.path();
    let other = "2".repeat(64);
    let sealed = || {
        let objects = stored(dir)
            .into_iter()
            .filter(|(_, b)| b.starts_with(SEALED));
        objects.map(|(id, _)| id).next()
    };
    let id = record_crash(dir, &url, &other, sealed);
    let fix = verdict(dir, &["--json", "fix", &id, "--no-sandbox"]);
    assert_eq!(fix, "still_fails");
    fix_keep_check(dir, &id);
}

/// A MySQL database for the trial 22 test, dropped when the test ends: a new
/// database on the shared server, or a container.
enum Mysql {
    Shared { admin: String, database: String },
    Container(String),
}

impl Mysql {
    fn start() -> Option<(Mysql, String)> {
        let n = NEXT_SERVER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let database = format!("reproit_crash_{}_{n}", std::process::id());
        if let Ok(admin) = std::env::var("REPROIT_TEST_MYSQL_URL") {
            let create = format!("CREATE DATABASE {database}");
            block_on(async {
                let mut connection = MySqlConnection::connect(&admin).await.unwrap();
                connection.execute(create.as_str()).await.unwrap();
            });
            let url = format!("{}/{database}", admin.trim_end_matches('/'));
            return Some((Mysql::Shared { admin, database }, url));
        }
        let mut info = Command::new("docker");
        info.arg("info").stdout(Stdio::null()).stderr(Stdio::null());
        if !info.status().is_ok_and(|status| status.success()) {
            return None;
        }
        let name = format!("reproit-crash-pending-mysql-{}-{n}", std::process::id());
        let args = [
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "-p",
            "127.0.0.1::3306",
        ];
        let env = ["-e", "MYSQL_ALLOW_EMPTY_PASSWORD=yes", "-e"];
        let image = [&format!("MYSQL_DATABASE={database}"), "mysql:8.4"];
        let (started, out) = run(Command::new("docker")
            .args(common::docker::owned(&args))
            .args(env)
            .args(image));
        let server = Mysql::Container(name.clone());
        assert!(started, "docker run: {out}");
        let (_, out) = run(Command::new("docker").args(["port", &name, "3306"]));
        let port = out.lines().next().unwrap().rsplit(':').next().unwrap();
        let url = format!("mysql://root@127.0.0.1:{}/{database}", port.trim());
        // The image runs its init scripts on a server with no TCP, then
        // starts it again. A connection over TCP works only after that.
        let deadline = Instant::now() + Duration::from_secs(180);
        while !block_on(async { MySqlConnection::connect(&url).await.is_ok() }) {
            assert!(Instant::now() < deadline, "mysql did not start");
            std::thread::sleep(Duration::from_millis(250));
        }
        Some((server, url))
    }
}

impl Drop for Mysql {
    fn drop(&mut self) {
        match self {
            Mysql::Shared { admin, database } => block_on(async {
                let mut connection = MySqlConnection::connect(admin).await.unwrap();
                let drop = format!("DROP DATABASE IF EXISTS {database}");
                let _ = connection.execute(drop.as_str()).await;
            }),
            Mysql::Container(name) => {
                let _ = run(Command::new("docker").args(["rm", "-f", "-v", name]));
            }
        }
    }
}

/// Records the crash of trial 22: another session locks the table, the
/// insert waits for the metadata lock, the app is killed, and the next start
/// makes the capture.
fn record_mysql_crash(dir: &Path, url: &str) -> Capture {
    let (mut app, port) = start_app(dir, ("MYSQL_URL", url), JOURNAL_KEY);
    assert!(fetch(port, "/health").contains("ok"));
    let mut lock = block_on(MySqlConnection::connect(url)).unwrap();
    block_on(lock.execute("LOCK TABLES customers WRITE")).unwrap();
    let _waiting = send(port, &format!("/customers/add/{EMAIL}"));
    let mut watch = block_on(MySqlConnection::connect(url)).unwrap();
    let waits = "SELECT count(*) FROM information_schema.processlist \
                 WHERE state = 'Waiting for table metadata lock'";
    let deadline = Instant::now() + DEADLINE;
    while block_on(sqlx::query_scalar::<_, i64>(waits).fetch_one(&mut watch)).unwrap() == 0 {
        assert!(Instant::now() < deadline, "the insert never waited");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(1_500));
    app.0.kill().unwrap();
    app.0.wait().unwrap();
    block_on(lock.execute("UNLOCK TABLES")).unwrap();
    let journal = journal_text(dir);
    assert!(journal.contains(r#""t":"pending""#), "{journal}");
    assert!(!journal.contains(EMAIL), "a journal record holds the email");
    let _next = start_app(dir, ("MYSQL_URL", url), JOURNAL_KEY);
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(crash) = captures(dir).into_iter().find(|c| c.crash.is_some()) {
            break crash;
        }
        assert!(Instant::now() < deadline, "no crash capture");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_mysql_insert_pending_at_a_kill_is_held_in_seeded_replay_and_a_lock_timeout_fixes_it() {
    let Some((_server, url)) = Mysql::start() else {
        eprintln!("skipped: no REPROIT_TEST_MYSQL_URL and no Docker");
        return;
    };
    let project = project();
    let dir = project.path();
    let crash = record_mysql_crash(dir, &url);
    let text = serde_json::to_string(&crash).unwrap();
    assert!(!text.contains(EMAIL), "the capture holds the email: {text}");
    let (call, waited) = pending(&crash);
    assert!(waited >= 1_000, "pending for {waited} ms: {call:?}");
    let insert = call
        .statement()
        .is_some_and(|(_, sql, _)| sql == MYSQL_INSERT);
    assert!(insert, "{call:?}");
    let id = crash.id.to_string();
    let fix = || verdict(dir, &["--json", "fix", "--no-sandbox", &id]);
    // `check --seeded` runs seeded replay of the unchanged app.
    let seeded = || verdict(dir, &["--json", "check", "--seeded", "--no-sandbox", &id]);
    assert_eq!(fix(), "still_fails");
    // Seeded replay is Unix only (decision 97).
    if cfg!(windows) {
        assert_eq!(seeded(), "unsupported (seeded)");
        return;
    }
    // The unchanged app waits on the lock of seeded replay until the crash.
    assert_eq!(seeded(), "still_fails (seeded)");
    std::fs::write(dir.join("lock-timeout"), "").unwrap();
    assert_eq!(fix(), "fixed (seeded)");
    let (kept, out) = reproit(dir, &["keep", &id, "--no-sandbox"]);
    assert!(kept, "{out}");
    for args in [
        &["check", "--no-sandbox"][..],
        &["--json", "check", "--no-sandbox"],
    ] {
        let (checked, out) = reproit(dir, args);
        assert!(checked, "{out}");
    }
}

/// Trial 34 (decision 303): another session holds a row lock, the insert of
/// a transaction waits for it, the client gives up after two seconds, and
/// the app is killed. The drop of the request cancels its operation: the
/// failure capture holds the insert with no end, between BEGIN and the
/// ROLLBACK of the dropped transaction.
fn record_cancelled_insert(dir: &Path, url: &str) -> Capture {
    let (mut app, port) = start_app(dir, ("MYSQL_URL", url), JOURNAL_KEY);
    assert!(fetch(port, "/health").contains("ok"));
    let mut lock = block_on(MySqlConnection::connect(url)).unwrap();
    block_on(lock.execute("BEGIN")).unwrap();
    block_on(lock.execute("SELECT * FROM customers FOR UPDATE")).unwrap();
    let mut waiting = send(port, &format!("/customers/tx/{EMAIL}"));
    waiting
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut response = String::new();
    let read = waiting.read_to_string(&mut response);
    assert!(read.is_err() && response.is_empty(), "answered: {response}");
    drop(waiting);
    // The capture of the cancel reaches the sink before the kill.
    let deadline = Instant::now() + DEADLINE;
    let cancelled = |c: &Capture| {
        c.target
            .outcome
            .error
            .as_ref()
            .is_some_and(|e| e.error_type == "cancelled")
    };
    let capture = loop {
        if let Some(capture) = captures(dir).into_iter().find(cancelled) {
            break capture;
        }
        assert!(Instant::now() < deadline, "no capture of the cancel");
        std::thread::sleep(Duration::from_millis(100));
    };
    app.0.kill().unwrap();
    app.0.wait().unwrap();
    block_on(lock.execute("ROLLBACK")).unwrap();
    capture
}

#[test]
fn a_request_cancelled_in_a_lock_wait_replays_to_the_cancel_and_a_server_timeout_fixes_it() {
    // The new SET runs in seeded replay, which is Unix only (decision 97).
    if cfg!(windows) {
        return;
    }
    let Some((_server, url)) = Mysql::start() else {
        eprintln!("skipped: no REPROIT_TEST_MYSQL_URL and no Docker");
        return;
    };
    let project = project();
    let dir = project.path();
    let capture = record_cancelled_insert(dir, &url);
    assert!(capture.crash.is_none());
    let sql: Vec<&str> = capture
        .target
        .effects
        .iter()
        .filter_map(|e| Some(e.call.statement()?.1))
        .collect();
    assert_eq!(sql, ["BEGIN", MYSQL_INSERT, "ROLLBACK"]);
    let (call, waited) = pending(&capture);
    assert!(waited >= 1_500, "dropped after {waited} ms: {call:?}");
    let id = capture.id.to_string();
    let out = reproit(dir, &["fix", &id, "--no-sandbox"]).1;
    assert!(out.contains("still_fails (recorded)"), "{out}");
    assert!(out.contains(": replay reached the cancel: after"), "{out}");
    assert!(
        out.contains("a timeout on the call or on the database server"),
        "{out}"
    );
    let seeded = verdict(dir, &["--json", "check", "--seeded", "--no-sandbox", &id]);
    assert_eq!(seeded, "still_fails (seeded)");
    std::fs::write(dir.join("innodb-timeout"), "").unwrap();
    let fixed = verdict(dir, &["--json", "fix", &id, "--no-sandbox"]);
    assert_eq!(fixed, "different_failure (seeded)");
    let started = Instant::now();
    let keep = ["keep", &id, "--expect", "503", "--no-sandbox"];
    let (kept, out) = reproit(dir, &keep);
    let held = "fixed (expected failure: status 503, seeded)";
    assert!(kept && out.contains(held), "{out}");
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "keep took {:?}",
        started.elapsed()
    );
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    assert!(checked && out.contains(held), "{out}");
    std::fs::remove_file(dir.join("innodb-timeout")).unwrap();
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    assert!(!checked && out.contains("FAIL still_fails"), "{out}");
}

/// A Redis server that answers each command with `+OK` but never answers a
/// `GET`, as a Redis that stops answering does. It sends on `got` for each
/// `GET`.
fn silent_redis(got: std::sync::mpsc::Sender<()>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let got = got.clone();
            std::thread::spawn(move || serve_silent(stream, &got));
        }
    });
    url
}

fn serve_silent(stream: TcpStream, got: &std::sync::mpsc::Sender<()>) {
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    while let Some(name) = read_command(&mut reader) {
        if name.eq_ignore_ascii_case("GET") {
            let _ = got.send(());
        } else if writer.write_all(b"+OK\r\n").is_err() {
            return;
        }
    }
}

/// The name of the next RESP command: `*n`, then n bulk strings.
fn read_command(reader: &mut impl BufRead) -> Option<String> {
    let mut line = String::new();
    reader.read_line(&mut line).ok().filter(|read| *read > 0)?;
    let count: usize = line.trim().strip_prefix('*')?.parse().ok()?;
    let mut name = None;
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).ok()?;
        let length: usize = line.trim().strip_prefix('$')?.parse().ok()?;
        let mut data = vec![0; length.checked_add(2)?];
        reader.read_exact(&mut data).ok()?;
        name.get_or_insert_with(|| String::from_utf8_lossy(&data[..length]).into_owned());
    }
    name
}

#[test]
fn a_redis_command_pending_at_a_kill_ends_with_the_response_timeout_of_a_fix() {
    let (got, gets) = std::sync::mpsc::channel();
    let url = silent_redis(got);
    let project = project();
    let dir = project.path();
    let (mut app, port) = start_app(dir, ("REDIS_URL", &url), JOURNAL_KEY);
    assert!(fetch(port, "/health").contains("ok"));
    let _waiting = send(port, "/cache/greeting");
    gets.recv_timeout(DEADLINE)
        .expect("the GET never reached Redis");
    std::thread::sleep(Duration::from_millis(1_500));
    app.0.kill().unwrap();
    app.0.wait().unwrap();
    let journal = journal_text(dir);
    assert!(journal.contains(r#""t":"pending""#), "{journal}");
    let _next = start_app(dir, ("REDIS_URL", &url), JOURNAL_KEY);
    let deadline = Instant::now() + DEADLINE;
    let crash = loop {
        if let Some(crash) = captures(dir).into_iter().find(|c| c.crash.is_some()) {
            break crash;
        }
        assert!(Instant::now() < deadline, "no crash capture");
        std::thread::sleep(Duration::from_millis(100));
    };
    let (call, waited) = pending(&crash);
    assert!(waited >= 1_000, "pending for {waited} ms: {call:?}");
    let get = reproit_record::Call::Cache {
        command: "GET".into(),
        args: vec![serde_json::json!("greeting")],
    };
    assert_eq!(call, &get);
    let id = crash.id.to_string();
    // With no response timeout the GET waits until the crash.
    assert_eq!(
        verdict(dir, &["--json", "fix", &id, "--no-sandbox"]),
        "still_fails"
    );
    // The 500 ms timeout of the fix ends before the crash: `fixed`.
    fix_keep_check(dir, &id);
}

/// Cuts the journal after the BEGIN of GET /customers/enrich, as a lost tail
/// or a call too new for a pending record leaves it (decision 266).
fn cut_after_begin(dir: &Path) {
    use reproit_engine::journal::{ACTIVE_AT, HEADER_BYTES, RING_AT, STARTUP_BYTES, half_bytes};
    let entries = std::fs::read_dir(dir.join("journal")).unwrap().flatten();
    let path = entries
        .map(|e| e.path())
        .find(|p| p.extension() == Some("journal".as_ref()));
    let path = path.expect("no journal");
    let mut bytes = std::fs::read(&path).unwrap();
    let key = JournalKey::parse(JOURNAL_KEY).unwrap();
    let texts = reproit_engine::journal::record_texts(&bytes, &key).unwrap();
    let at = |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let (active, half) = (
        at(&bytes, ACTIVE_AT).min(1) as usize,
        half_bytes(bytes.len()),
    );
    let areas = [
        (HEADER_BYTES, STARTUP_BYTES),
        (RING_AT + (1 - active) * half, half),
    ];
    let mut starts = Vec::new();
    for (start, size) in areas.into_iter().chain([(RING_AT + active * half, half)]) {
        let mut next = start;
        while let length @ 1.. = at(&bytes, next) as usize
            && next + 4 + length <= start + size
        {
            starts.push(next);
            next += 4 + length;
        }
    }
    assert_eq!(
        starts.len(),
        texts.len(),
        "the walk differs from the reader"
    );
    let id = texts
        .iter()
        .find(|t| t.contains(r#""t":"begin""#) && t.contains("enrich"));
    let id: serde_json::Value = serde_json::from_str(id.expect("no begin of enrich")).unwrap();
    let ours = |t: &&String| t.contains(&format!(r#""id":{}"#, id["id"]));
    // The result of BEGIN, not its pending record: the disk thread writes a
    // pending record only for a call still in flight at its tick, so BEGIN
    // has one in some runs.
    let begin = texts
        .iter()
        .position(|t| ours(&t) && t.contains(r#""t":"effect""#) && t.contains(r#""sql":"BEGIN""#));
    let cut = starts[begin.expect("no BEGIN record") + 1];
    bytes[cut..cut + 4].fill(0);
    std::fs::write(&path, bytes).unwrap();
}

/// A partner that takes each request and never answers it. It sends on `got`
/// for each request.
fn silent_partner(got: std::sync::mpsc::Sender<()>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/status/200", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0; 4096]);
            let _ = got.send(());
            held.push(stream);
        }
    });
    url
}

/// Trial 25: a crash capture of the request with the BEGIN only. `sealed`:
/// the next start cannot open the journal and makes a sealed crash object.
fn record_cut_crash(dir: &Path, url: &str, sealed: bool) -> String {
    let (got, calls) = std::sync::mpsc::channel();
    let env = [("PG_URL", url), ("PARTNER_URL", &silent_partner(got))];
    let (mut app, port) = start_app_with(dir, &env, JOURNAL_KEY);
    assert!(fetch(port, "/health").contains("ok"));
    let _waiting = send(port, &format!("/customers/enrich/{EMAIL}"));
    calls
        .recv_timeout(DEADLINE)
        .expect("the partner call never came");
    std::thread::sleep(Duration::from_millis(1_500));
    app.0.kill().unwrap();
    app.0.wait().unwrap();
    // A slow startup call can leave its own pending record before its
    // result, so only the pending record of the target counts. Only its
    // partner call waits at the crash: a BEGIN can have a pending record
    // that its result ends.
    let target_pending = |dir: &Path| {
        let text = journal_text(dir);
        let begin = text
            .lines()
            .find(|l| l.contains(r#""t":"begin""#) && l.contains("enrich"));
        let id: serde_json::Value =
            serde_json::from_str(begin.expect("no begin of enrich")).unwrap();
        let ours = format!(r#""id":{}"#, id["id"]);
        text.lines().any(|l| {
            l.contains(r#""t":"pending""#) && l.contains(&ours) && l.contains(r#""kind":"http""#)
        })
    };
    assert!(target_pending(dir));
    cut_after_begin(dir);
    assert!(!target_pending(dir));
    let next_key = if sealed {
        "3".repeat(64)
    } else {
        JOURNAL_KEY.to_owned()
    };
    let _next = start_app_with(dir, &env, &next_key);
    let deadline = Instant::now() + DEADLINE;
    loop {
        let objects = stored(dir).into_iter();
        let found = objects
            .filter(|(_, b)| sealed == b.starts_with(SEALED))
            .find(|(_, b)| sealed || decode_capture(b).is_ok_and(|c| c.crash.is_some()));
        if let Some((id, bytes)) = found {
            if !sealed {
                let target = decode_capture(&bytes).unwrap().target;
                let begin = target.effects.iter().map(|e| e.call.statement());
                let begin: Vec<_> = begin.map(|s| s.map(|(_, sql, _)| sql.to_owned())).collect();
                assert_eq!(begin, [Some("BEGIN".to_owned())], "{:?}", target.effects);
            }
            break id;
        }
        assert!(Instant::now() < deadline, "no crash capture");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_crash_recording_that_ends_after_begin_ends_there_and_a_moved_call_fixes_it() {
    let Some((_server, url)) = Server::start() else {
        eprintln!("skipped: no REPROIT_TEST_POSTGRES_URL and no Docker");
        return;
    };
    // Seeded replay is Unix only (decision 97), and the INSERT needs it.
    if cfg!(windows) {
        return;
    }
    let project = project();
    let dir = project.path();
    let id = record_cut_crash(dir, &url, false);
    let fix = |args: &[&str]| {
        reproit(
            dir,
            &[&["--json", "fix", &id, "--no-sandbox"], args].concat(),
        )
    };
    let json = |out: &str| -> serde_json::Value {
        serde_json::from_str(&out[out.find('{').unwrap()..=out.rfind('}').unwrap()]).unwrap()
    };
    // The unchanged app runs the INSERT in seeded replay and ends at the
    // partner call, past the end of the recording.
    let unchanged = json(&fix(&[]).1);
    assert_eq!(
        (&unchanged["verdict"], &unchanged["seeded"]),
        (&"still_fails".into(), &true.into())
    );
    let detail = unchanged["detail"].as_str().unwrap();
    assert!(detail.contains("ends before http GET"), "{detail}");
    // The fix calls the partner first, before the recorded BEGIN: a new call.
    std::fs::write(dir.join("moved"), "").unwrap();
    let moved = json(&fix(&[]).1);
    assert_eq!(moved["verdict"], "diverged", "{moved}");
    let key = moved["stopped_at"]["call_key"].as_str().unwrap().to_owned();
    let answer = dir.join("partner.json");
    let ok = r#"{"ok":{"status":200,"headers":[],"body":{"encoding":"empty"}}}"#;
    std::fs::write(&answer, ok).unwrap();
    let answer = ["--answer", &key, answer.to_str().unwrap()];
    // The answer cannot fill in the partner call of the unchanged app.
    std::fs::remove_file(dir.join("moved")).unwrap();
    let (answered, out) = fix(&answer);
    assert!(
        !answered && out.contains("replay did not stop at this call"),
        "{out}"
    );
    std::fs::write(dir.join("moved"), "").unwrap();
    assert_eq!(
        verdict(
            dir,
            &[&["--json", "fix", &id, "--no-sandbox"][..], &answer].concat()
        ),
        "fixed (seeded)"
    );
    let (kept, out) = reproit(dir, &[&["keep", &id, "--no-sandbox"][..], &answer].concat());
    assert!(kept, "{out}");
    for args in [
        &["check", "--no-sandbox"][..],
        &["--json", "check", "--no-sandbox"],
    ] {
        let (checked, out) = reproit(dir, args);
        assert!(checked, "{out}");
    }
    // The same crash as a sealed crash object, as in trial 25.
    let project = self::project();
    let dir = project.path();
    let id = record_cut_crash(dir, &url, true);
    let fix = verdict(dir, &["--json", "fix", &id, "--no-sandbox"]);
    assert_eq!(fix, "still_fails (seeded)");
}
