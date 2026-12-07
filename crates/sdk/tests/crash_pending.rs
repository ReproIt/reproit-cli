//! Trial 20 (decisions 240 and 241): a request waits for a query on a locked
//! table, and the process is killed. The next start makes a crash capture in
//! which the query is pending, not missing. `fix` gives `still_fails` for the
//! app that still waits, and `fixed` for a fix that adds a query timeout.
//! `keep` and `check` pass. The email in the path and in the query parameter
//! is in no journal record, no capture, and no output of `bugs`, `fix`,
//! `keep`, or `check`.
//!
//! The test binary is also the app: `app` is an ignored test that runs only
//! when `REPROIT_MODE` is set. The CLI binary must be built
//! (`cargo build -p reproit-cli`). Postgres comes from
//! `REPROIT_TEST_POSTGRES_URL` (a user that can create a database), else
//! from Docker. Without both the test is skipped.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::Path as Segment;
use axum::http::StatusCode;
use axum::routing::get;
use reproit::sqlx::{PgPool, query_scalar, raw_sql};
use reproit_engine::journal::seal::JournalKey;
use reproit_record::{Capture, decode_capture};
use sqlx::{Connection, Executor, PgConnection};

static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

const DEADLINE: Duration = Duration::from_secs(30);
const COMMAND_TIME: Duration = Duration::from_secs(300);
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";
/// The same journal key in both runs, so the test reads the journal and the
/// next start opens it.
const JOURNAL_KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";
/// An address at a test domain: trial 20 found one in clear (decision 241).
const EMAIL: &str = "ann.crash@example.com";
const MIGRATION: &str = "CREATE TABLE IF NOT EXISTS customers (id int8 PRIMARY KEY, \
                         email text NOT NULL); INSERT INTO customers VALUES (1, \
                         'ann.crash@example.com') ON CONFLICT DO NOTHING;";
const SQL: &str = "SELECT id FROM customers WHERE email = $1";

/// Waits for the row. The fix gives up after one second, so a locked table
/// answers 423 and the process lives.
async fn by_email(
    axum::extract::State(pool): axum::extract::State<PgPool>,
    Segment(email): Segment<String>,
) -> (StatusCode, String) {
    let query = query_scalar::<_, i64>(SQL).bind(email).fetch_one(&pool);
    let found = if Path::new("fixed").exists() {
        match reproit::time::timeout(Duration::from_secs(1), query).await {
            Ok(found) => found,
            Err(_) => return (StatusCode::LOCKED, "busy, try again".into()),
        }
    } else {
        query.await
    };
    match found {
        Ok(id) => (StatusCode::OK, id.to_string()),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[test]
#[ignore = "the app process of the crash test"]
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
        let url = reproit::env::var("PG_URL").unwrap();
        let pool = PgPool::connect(&url).await.unwrap();
        raw_sql(MIGRATION).execute(&pool).await.unwrap();
        let router = Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/customers/by-email/{email}", get(by_email))
            .with_state(pool)
            .layer(reproit::Layer::new());
        let port: u16 = std::env::var("CRASH_APP_PORT").unwrap().parse().unwrap();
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

/// A Postgres database for this test, dropped when the test ends: a new
/// database on the shared server, or a container.
enum Server {
    Shared { admin: String, database: String },
    Container(String),
}

impl Server {
    fn start() -> Option<(Server, String)> {
        if let Ok(admin) = std::env::var("REPROIT_TEST_POSTGRES_URL") {
            let database = format!("reproit_crash_{}", std::process::id());
            block_on(async {
                let mut connection = PgConnection::connect(&admin).await.unwrap();
                let create = format!("CREATE DATABASE {database}");
                connection.execute(create.as_str()).await.unwrap();
            });
            let (base, _) = admin.rsplit_once('/').unwrap();
            let url = format!("{base}/{database}");
            return Some((Server::Shared { admin, database }, url));
        }
        let docker = run(Command::new("docker").arg("info")).0;
        if !docker {
            return None;
        }
        let name = format!("reproit-crash-pending-{}", std::process::id());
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
        let (started, out) = run(Command::new("docker").args(args).args(env));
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
                let _ = run(Command::new("docker").args(["rm", "-f", name]));
            }
        }
    }
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    runtime.unwrap().block_on(future)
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

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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

fn start_app(dir: &Path, url: &str, port: u16) -> Child {
    let exe = std::env::current_exe().unwrap();
    Command::new(&exe)
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_REDACT_KEY", REDACT_KEY)
        .env("REPROIT_JOURNAL_KEY", JOURNAL_KEY)
        .env("REPROIT_JOURNAL_DIR", dir.join("journal"))
        .env("CRASH_APP_PORT", port.to_string())
        .env("PG_URL", url)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap()
}

fn captures(dir: &Path) -> Vec<Capture> {
    let opener = reproit_engine::sink::seal::Opener::parse(Some(&SEAL.1)).unwrap();
    let entries = std::fs::read_dir(dir.join(".reproit/captures")).into_iter();
    let paths = entries.flatten().map(|entry| entry.unwrap().path());
    let json = paths.filter(|path| path.extension().is_some_and(|ext| ext == "json"));
    let open = |path| opener.open(&std::fs::read(path).unwrap()).unwrap();
    json.map(|path| decode_capture(&open(path)).unwrap())
        .collect()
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

/// Records the crash: the query waits for the lock, the app is killed, and
/// the next start makes the capture.
fn record_crash(dir: &Path, url: &str) -> Capture {
    let port = free_port();
    let mut app = start_app(dir, url, port);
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
    std::thread::sleep(Duration::from_millis(1_500));
    app.kill().unwrap();
    app.wait().unwrap();
    block_on(lock.execute("ROLLBACK")).unwrap();
    let journal = journal_text(dir);
    assert!(journal.contains(r#""t":"pending""#), "{journal}");
    assert!(!journal.contains(EMAIL), "a journal record holds the email");
    let mut next = start_app(dir, url, free_port());
    let deadline = Instant::now() + DEADLINE;
    let crash = loop {
        if let Some(crash) = captures(dir).into_iter().find(|c| c.crash.is_some()) {
            break crash;
        }
        assert!(Instant::now() < deadline, "no crash capture");
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = next.kill();
    let _ = next.wait();
    crash
}

#[test]
fn a_query_pending_at_a_kill_replays_as_the_crash_and_a_timeout_fixes_it() {
    let Some((_server, url)) = Server::start() else {
        eprintln!("skipped: no REPROIT_TEST_POSTGRES_URL and no Docker");
        return;
    };
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    let exe = std::env::current_exe().unwrap();
    let start = format!("'{}' --ignored --exact app --nocapture", exe.display());
    let config = format!(
        "[app]\nstart = \"{}\"\n\n[sink]\npublic_key = \"{}\"\n",
        start.replace('\\', "\\\\"),
        SEAL.0
    );
    std::fs::write(dir.join("reproit.toml"), config).unwrap();
    let crash = record_crash(dir, &url);
    let text = serde_json::to_string(&crash).unwrap();
    assert!(!text.contains(EMAIL), "the capture holds the email: {text}");
    let pending = crash.target.effects.iter().find(|e| e.pending_ms.is_some());
    let waited = pending.expect("no pending query").pending_ms.unwrap();
    assert!(waited >= 1_000, "pending for {waited} ms");
    let id = crash.id.to_string();
    let (_, bugs) = reproit(dir, &["bugs", "--captures"]);
    assert!(bugs.contains(&id), "{bugs}");
    let (_, before) = reproit(dir, &["fix", &id, "--no-sandbox", "--json"]);
    assert!(before.contains(r#""verdict": "still_fails""#), "{before}");
    std::fs::write(dir.join("fixed"), "").unwrap();
    let (_, after) = reproit(dir, &["fix", &id, "--no-sandbox", "--json"]);
    assert!(after.contains(r#""verdict": "fixed""#), "{after}");
    let (kept, out) = reproit(dir, &["keep", &id, "--no-sandbox"]);
    assert!(kept, "{out}");
    let (checked, out) = reproit(dir, &["check", "--no-sandbox"]);
    assert!(checked, "{out}");
}
