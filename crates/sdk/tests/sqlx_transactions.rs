//! Transactions and pooled connections of `reproit::sqlx` (decision 226),
//! against a real Postgres 17 and MySQL 8 in Docker, through the real CLI.
//! For each database the app moves money in a transaction with a savepoint
//! that rolls back, rolls back a transaction on purpose, and has a bug: a
//! second insert in a transaction hits a duplicate key, and the error drops
//! the open transaction. Every statement, also BEGIN, COMMIT, ROLLBACK, and
//! the rollback of the drop, is recorded. `check` gives `same` for the
//! successes, `fix` gives `still_fails`, then `fixed`, and `keep` and
//! `check` pass. For each database `check --seeded` runs the transaction
//! live, and a fix that changes its SQL gives `fixed (seeded)` (decision 227
//! for MySQL).
//!
//! The test binary is also the app: `app` is an ignored test that runs only
//! when `REPROIT_MODE` is set. The CLI binary must be built
//! (`cargo build -p reproit-cli`). Without Docker the test is skipped.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use reproit::sqlx::{
    Error, Executor, MySql, MySqlConnection, MySqlPool, PgConnection, PgPool, Postgres,
    Transaction, query, query_scalar, raw_sql,
};
use reproit_record::{Call, Capture, Label, decode_capture};
use serde_json::{Value, json};

/// A key pair made at run time, so no private key is committed.
static SEAL: std::sync::LazyLock<(String, String)> =
    std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

/// Each request, capture wait, and app start.
const DEADLINE: Duration = Duration::from_secs(30);
/// Each CLI and Docker command.
const COMMAND_TIME: Duration = Duration::from_secs(600);
/// MySQL runs its init scripts, then starts again.
const SERVER_START: Duration = Duration::from_secs(180);
/// The `REPROIT_REDACT_KEY` of the recording app (decision 222).
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";

const PG_MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS accounts (id int8 PRIMARY KEY, balance int8 NOT NULL);
    INSERT INTO accounts VALUES (1, 100), (2, 100) ON CONFLICT DO NOTHING;
    CREATE TABLE IF NOT EXISTS notes (id bigserial PRIMARY KEY, body text NOT NULL);
    INSERT INTO notes (body) SELECT 'first' WHERE NOT EXISTS (SELECT 1 FROM notes);";

const MY_MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS accounts (id BIGINT PRIMARY KEY, balance BIGINT NOT NULL);
    INSERT IGNORE INTO accounts VALUES (1, 100), (2, 100);
    CREATE TABLE IF NOT EXISTS notes (id BIGINT AUTO_INCREMENT PRIMARY KEY,
        body VARCHAR(40) NOT NULL);
    INSERT IGNORE INTO notes VALUES (1, 'first');";

type Res<T> = Result<T, Error>;

/// A generic executor, as `sqlx` code writes it: a pool or `&mut *tx`.
async fn pg_balance<'e, E: Executor<'e, Database = Postgres>>(executor: E, id: i64) -> Res<i64> {
    let sql = "SELECT balance FROM accounts WHERE id = $1";
    query_scalar(sql).bind(id).fetch_one(executor).await
}

async fn pg_move(tx: &mut Transaction<'_, Postgres>, amount: i64) -> Res<()> {
    let sql = "UPDATE accounts SET balance = balance + $1 WHERE id = $2";
    query(sql)
        .bind(-amount)
        .bind(1_i64)
        .execute(&mut **tx)
        .await?;
    query(sql)
        .bind(amount)
        .bind(2_i64)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Moves 10 and commits. A savepoint moves 5 more and rolls back.
async fn pg_transfer(pool: &PgPool) -> Res<Value> {
    let mut tx = pool.begin().await?;
    pg_move(&mut tx, 10).await?;
    let mut nested = tx.begin().await?;
    pg_move(&mut nested, 5).await?;
    nested.rollback().await?;
    let balances = [
        pg_balance(&mut *tx, 1).await?,
        pg_balance(&mut *tx, 2).await?,
    ];
    tx.commit().await?;
    Ok(json!(balances))
}

async fn pg_notes(connection: &mut PgConnection) -> Res<i64> {
    let count = query_scalar("SELECT count(*) FROM notes");
    count.fetch_one(connection).await
}

/// An insert that rolls back, then a count on a pooled connection.
async fn pg_undo(pool: &PgPool) -> Res<Value> {
    let mut tx = pool.begin().await?;
    let insert = query("INSERT INTO notes (body) VALUES ($1)").bind("undone");
    insert.execute(&mut *tx).await?;
    tx.rollback().await?;
    let mut connection = pool.acquire().await?;
    Ok(json!(pg_notes(&mut connection).await?))
}

/// The bug: note 1 exists, so the second insert fails and `?` drops the
/// open transaction. `fixed-sql` changes the SQL, which only seeded replay
/// can run.
async fn pg_save(pool: &PgPool) -> Res<&'static str> {
    let mut tx = pool.begin().await?;
    let draft = query("INSERT INTO notes (body) VALUES ($1)").bind("draft");
    draft.execute(&mut *tx).await?;
    let sql = if Path::new("fixed-sql").exists() {
        "INSERT INTO notes (id, body) VALUES (1, $1) ON CONFLICT DO NOTHING"
    } else {
        "INSERT INTO notes (id, body) VALUES (1, $1)"
    };
    query(sql).bind("again").execute(&mut *tx).await?;
    tx.commit().await?;
    Ok("saved")
}

async fn my_balance<'e, E: Executor<'e, Database = MySql>>(executor: E, id: i64) -> Res<i64> {
    let sql = "SELECT balance FROM accounts WHERE id = ?";
    query_scalar(sql).bind(id).fetch_one(executor).await
}

async fn my_move(tx: &mut Transaction<'_, MySql>, amount: i64) -> Res<()> {
    let sql = "UPDATE accounts SET balance = balance + ? WHERE id = ?";
    query(sql)
        .bind(-amount)
        .bind(1_i64)
        .execute(&mut **tx)
        .await?;
    query(sql)
        .bind(amount)
        .bind(2_i64)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn my_transfer(pool: &MySqlPool) -> Res<Value> {
    let mut tx = pool.begin().await?;
    my_move(&mut tx, 10).await?;
    let mut nested = tx.begin().await?;
    my_move(&mut nested, 5).await?;
    nested.rollback().await?;
    let balances = [
        my_balance(&mut *tx, 1).await?,
        my_balance(&mut *tx, 2).await?,
    ];
    tx.commit().await?;
    Ok(json!(balances))
}

async fn my_notes(connection: &mut MySqlConnection) -> Res<i64> {
    let count = query_scalar("SELECT count(*) FROM notes");
    count.fetch_one(connection).await
}

async fn my_undo(pool: &MySqlPool) -> Res<Value> {
    let mut tx = pool.begin().await?;
    let insert = query("INSERT INTO notes (body) VALUES (?)").bind("undone");
    insert.execute(&mut *tx).await?;
    tx.rollback().await?;
    let mut connection = pool.acquire().await?;
    Ok(json!(my_notes(&mut connection).await?))
}

async fn my_save(pool: &MySqlPool) -> Res<&'static str> {
    let mut tx = pool.begin().await?;
    let draft = query("INSERT INTO notes (body) VALUES (?)").bind("draft");
    draft.execute(&mut *tx).await?;
    let sql = if Path::new("fixed-my-sql").exists() {
        "INSERT IGNORE INTO notes (id, body) VALUES (1, ?)"
    } else {
        "INSERT INTO notes (id, body) VALUES (1, ?)"
    };
    query(sql).bind("again").execute(&mut *tx).await?;
    tx.commit().await?;
    Ok("saved")
}

type Answer = (StatusCode, String);

/// The fix: a duplicate note is the client's conflict, not a failure.
fn answer(result: Res<impl ToString>) -> Answer {
    match result {
        Ok(body) => (StatusCode::OK, body.to_string()),
        Err(error) if error.is_unique_violation() && Path::new("fixed").exists() => {
            (StatusCode::CONFLICT, "the note exists".into())
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

#[derive(Clone)]
struct Pools {
    pg: PgPool,
    my: MySqlPool,
}

type State = axum::extract::State<Pools>;

#[test]
#[ignore = "the app process of the transaction round trip"]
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
        let pg = PgPool::connect(&reproit::env::var("PG_URL").unwrap())
            .await
            .unwrap();
        raw_sql(PG_MIGRATION).execute(&pg).await.unwrap();
        let my = MySqlPool::connect(&reproit::env::var("MY_URL").unwrap())
            .await
            .unwrap();
        raw_sql(MY_MIGRATION).execute(&my).await.unwrap();
        let router = Router::new()
            .route(
                "/pg/transfer",
                get(|s: State| async move { answer(pg_transfer(&s.0.pg).await) }),
            )
            .route(
                "/pg/undo",
                get(|s: State| async move { answer(pg_undo(&s.0.pg).await) }),
            )
            .route(
                "/pg/save",
                get(|s: State| async move { answer(pg_save(&s.0.pg).await) }),
            )
            .route(
                "/my/transfer",
                get(|s: State| async move { answer(my_transfer(&s.0.my).await) }),
            )
            .route(
                "/my/undo",
                get(|s: State| async move { answer(my_undo(&s.0.my).await) }),
            )
            .route(
                "/my/save",
                get(|s: State| async move { answer(my_save(&s.0.my).await) }),
            )
            .with_state(Pools { pg, my })
            .layer(reproit::Layer::new());
        let port: u16 = std::env::var("TX_APP_PORT").map_or(0, |port| port.parse().unwrap());
        reproit::serve(("127.0.0.1", port), router).await.unwrap();
    });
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

/// A container, removed when the test ends.
struct Container {
    name: String,
    port: u16,
}

impl Container {
    /// Starts `image` and waits until `probe` passes in it.
    fn start(name: &str, port: &str, env: &[&str], image: &str, probe: &[&str]) -> Container {
        let name = format!("reproit-sqlx-tx-{name}-{}", std::process::id());
        let mut args = vec!["run", "-d", "--rm", "--name", &name, "-p"];
        let published = format!("127.0.0.1::{port}");
        args.push(&published);
        for pair in env {
            args.extend(["-e", pair]);
        }
        args.push(image);
        let (started, out) = run(Command::new("docker").args(&args));
        let mut container = Container { name, port: 0 };
        assert!(started, "docker run: {out}");
        let (_, out) = run(Command::new("docker").args(["port", &container.name, port]));
        let first = out.lines().next().unwrap_or_default();
        container.port = first.rsplit(':').next().unwrap().trim().parse().unwrap();
        let deadline = Instant::now() + SERVER_START;
        let exec = ["exec", container.name.as_str()];
        while !run(Command::new("docker").args(exec).args(probe)).0 {
            assert!(Instant::now() < deadline, "{image} did not start");
            std::thread::sleep(Duration::from_millis(250));
        }
        container
    }
}

impl Drop for Container {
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
    let (ok, out) = run(command.env("REPROIT_PRIVATE_KEY", &SEAL.1));
    println!("reproit {}: {}", args.join(" "), out.trim());
    (ok, out)
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// The status and body of a GET, once the app listens.
fn request(port: u16, path: &str) -> (u16, String) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            stream.set_read_timeout(Some(DEADLINE)).unwrap();
            let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            let status = response.get(9..12).and_then(|s| s.parse().ok());
            let body = response.split("\r\n\r\n").nth(1).unwrap_or_default();
            return (status.unwrap_or(0), body.to_owned());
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

/// A project whose app is this test binary, with one capture for each GET,
/// which gives the status and body given.
fn record(urls: [String; 2], gets: &[(&str, u16, &str)]) -> (tempfile::TempDir, Vec<Capture>) {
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
    let app_port = free_port();
    let [pg, my] = urls;
    let mut app = Command::new(&exe)
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("REPROIT_MODE", "record")
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .env("REPROIT_REDACT_KEY", REDACT_KEY)
        .env("TX_APP_PORT", app_port.to_string())
        .env("PG_URL", pg)
        .env("MY_URL", my)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    for (path, status, body) in gets {
        let (got, text) = request(app_port, path);
        assert_eq!(got, *status, "GET {path}: {text}");
        assert!(text.contains(body), "GET {path}: {text}");
    }
    let deadline = Instant::now() + DEADLINE;
    let found = loop {
        let found = captures(dir);
        if found.len() >= gets.len() {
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

/// The statements of a capture in order, each with `!` when it failed.
fn statements(capture: &Capture) -> Vec<String> {
    let database = capture.target.effects.iter().filter_map(|effect| {
        let Call::Database { sql, .. } = &effect.call else {
            return None;
        };
        let failed = if effect.result.get("error").is_some() {
            "!"
        } else {
            ""
        };
        let words: Vec<&str> = sql.split_whitespace().take(3).collect();
        Some(format!("{}{failed}", words.join(" ")))
    });
    database.collect()
}

fn check_recorded(captures: &[Capture], db: &str) {
    let transfer = statements(capture(captures, &format!("GET /{db}/transfer")));
    let update = "UPDATE accounts SET";
    let select = "SELECT balance FROM";
    let expected = [
        "BEGIN",
        update,
        update,
        "SAVEPOINT _sqlx_savepoint_1",
        update,
        update,
        "ROLLBACK TO SAVEPOINT",
        select,
        select,
        "COMMIT",
    ];
    assert_eq!(transfer, expected, "{db} transfer");
    let undo = statements(capture(captures, &format!("GET /{db}/undo")));
    let insert = "INSERT INTO notes";
    assert_eq!(
        undo,
        ["BEGIN", insert, "ROLLBACK", "SELECT count(*) FROM"],
        "{db} undo"
    );
    let save = capture(captures, &format!("GET /{db}/save"));
    assert_eq!(save.label, Label::Failure);
    let insert_failed = format!("{insert}!");
    let expected = ["BEGIN", insert, &insert_failed, "ROLLBACK"];
    assert_eq!(statements(save), expected, "{db} save");
}

/// Strict replay, then the fix of the error path: `fixed`, kept and checked.
fn replay_and_fix(dir: &Path, captures: &[Capture], db: &str) -> String {
    for route in ["transfer", "undo"] {
        let id = capture(captures, &format!("GET /{db}/{route}"))
            .id
            .to_string();
        let (ok, out) = reproit(dir, &["check", &id]);
        assert!(ok && out.contains("same"), "check {db} {route}: {out}");
    }
    let save = capture(captures, &format!("GET /{db}/save")).id.to_string();
    let (_, out) = reproit(dir, &["fix", &save]);
    assert!(out.contains("still_fails (recorded)"), "{out}");
    save
}

#[test]
fn transactions_record_replay_and_fix() {
    if !docker_available() {
        eprintln!("SKIPPED transactions_record_replay_and_fix: Docker is absent");
        return;
    }
    cli();
    let pg_env = [
        "POSTGRES_USER=reproit",
        "POSTGRES_DB=app",
        "POSTGRES_HOST_AUTH_METHOD=trust",
    ];
    let pg_probe = [
        "pg_isready",
        "-h",
        "127.0.0.1",
        "-U",
        "reproit",
        "-d",
        "app",
    ];
    let postgres = Container::start("pg", "5432/tcp", &pg_env, "postgres:17-alpine", &pg_probe);
    let my_env = ["MYSQL_ALLOW_EMPTY_PASSWORD=yes", "MYSQL_DATABASE=app"];
    let my_probe = ["mysql", "-h127.0.0.1", "-uroot", "-e", "SELECT 1"];
    let mysql = Container::start("my", "3306/tcp", &my_env, "mysql:8", &my_probe);
    let urls = [
        format!("postgres://reproit@127.0.0.1:{}/app", postgres.port),
        format!("mysql://root@127.0.0.1:{}/app", mysql.port),
    ];
    // The failed insert and the rollback leave one note.
    let gets = [
        ("/pg/transfer", 200, "[90,110]"),
        ("/pg/save", 500, "23505"),
        ("/pg/undo", 200, "1"),
        ("/my/transfer", 200, "[90,110]"),
        ("/my/save", 500, "23000"),
        ("/my/undo", 200, "1"),
    ];
    let (project, captures) = record(urls, &gets);
    let dir = project.path();
    check_recorded(&captures, "pg");
    check_recorded(&captures, "my");
    let pg_save = replay_and_fix(dir, &captures, "pg");
    let my_save = replay_and_fix(dir, &captures, "my");

    // Seeded replay runs the transaction live in a new Postgres or MySQL.
    // Each database has its own fix file: the MySQL capture also holds the
    // Postgres save, whose calls then come from the recording.
    for (save, fix) in [(&pg_save, "fixed-sql"), (&my_save, "fixed-my-sql")] {
        let (_, out) = reproit(dir, &["check", "--seeded", save]);
        assert!(out.contains("still_fails (seeded)"), "{out}");
        std::fs::write(dir.join(fix), "").unwrap();
        let (_, out) = reproit(dir, &["fix", save]);
        assert!(out.contains("fixed (seeded)"), "{out}");
        std::fs::remove_file(dir.join(fix)).unwrap();
    }

    std::fs::write(dir.join("fixed"), "").unwrap();
    for save in [&pg_save, &my_save] {
        let (_, out) = reproit(dir, &["fix", save]);
        assert!(out.contains("fixed (recorded)"), "{out}");
        let (kept, out) = reproit(dir, &["keep", save]);
        assert!(kept, "{out}");
    }
    let (checked, out) = reproit(dir, &["check"]);
    assert!(checked && out.matches("ok   fixed").count() == 2, "{out}");
}
