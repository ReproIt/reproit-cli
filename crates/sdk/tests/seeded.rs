//! Column origins and seeded replay against a real Postgres and Redis in
//! Docker. Records requests in one process, then replays in a seeded process
//! through the real replay server. The test binary is also the app: `app` is
//! an ignored test that runs only when `SEEDED_APP` is set.
//!
//! The app reaches the servers only through the replay channel, as in a
//! seeded replay (decision 338): it gets the names of the stores and no
//! address, and its bridges open seeded streams. The replay server forwards
//! each stream to the port that the container publishes on `127.0.0.1`, as
//! the CLI does. Without Docker the test is skipped.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::get;
use reproit::sqlx::{PgRow, Row};
use reproit_engine::bridge::{Limit, Store, pipe};
use reproit_engine::matcher::Matcher;
use reproit_engine::serve::{
    ENV_MODE, ENV_SEEDED_DATABASE, ENV_SEEDED_STAND_INS, ENV_SEEDED_STORES, ENV_SOCKET, ENV_TOKEN,
    ReplayServer,
};
use reproit_record::{Call, Capture, Input, Operation, OperationId, Replayability, decode_capture};
use serde_json::{Value, json};
use sqlx::Column;

mod common;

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

const MIGRATION: &str = "
    CREATE TABLE IF NOT EXISTS owners (id int8 PRIMARY KEY, name text NOT NULL);
    CREATE TABLE IF NOT EXISTS todos (id int8 PRIMARY KEY, title text NOT NULL,
        owner int8 REFERENCES owners (id));
    CREATE SCHEMA IF NOT EXISTS audit;
    CREATE TABLE IF NOT EXISTS audit.events (id int8 PRIMARY KEY, note text);
    INSERT INTO owners VALUES (1, 'ada') ON CONFLICT DO NOTHING;
    INSERT INTO todos VALUES (1, 'write', 1), (2, 'test', 1) ON CONFLICT DO NOTHING;
    INSERT INTO audit.events VALUES (1, 'created') ON CONFLICT DO NOTHING;
    CREATE TABLE IF NOT EXISTS tokens (token uuid PRIMARY KEY, note text NOT NULL);
    INSERT INTO tokens VALUES ('00000000-0000-4000-8000-000000000001', 'reset')
        ON CONFLICT DO NOTHING;
    DO $$ BEGIN CREATE TYPE mood AS ENUM ('happy');
        EXCEPTION WHEN duplicate_object THEN NULL; END $$;";

const LIST_SQL: &str = "SELECT id, title FROM todos ORDER BY id";
/// `query_as_with` and `PgArguments`: the argument is recorded as a param.
const WITH_SQL: &str = "SELECT id, title FROM todos WHERE id = $1";
const MOOD_SQL: &str = "SELECT 'happy'::mood AS m";
/// The `REPROIT_REDACT_KEY` of the recording app: record mode needs one
/// (decision 222).
const REDACT_KEY: &str = "test-redact-key-0123456789abcdef0123456789abcdef";

/// A cast of a text parameter, which refuses a mask (decision 325).
const TOKEN_SQL: &str = "SELECT note FROM tokens WHERE token = $1::uuid";
const TOKEN_MASK: &str = "redacted-0123456789abcdef0123456789abcdef";

const JOIN_SQL: &str =
    "SELECT t.id, t.title, o.id, o.name FROM todos t JOIN owners o ON o.id = t.owner ORDER BY t.id";

#[derive(Clone)]
struct State {
    pool: reproit::sqlx::PgPool,
    redis: reproit::redis::Connection,
}

/// Each row as a JSON object. The columns here are `int8`, `int4`, or text.
async fn rows(state: &State, sql: &str) -> Value {
    let rows = reproit::sqlx::query(sql)
        .fetch_all(&state.pool)
        .await
        .unwrap();
    let cell = |row: &PgRow, index: usize| -> Value {
        let int = row.try_get::<Option<i64>, _>(index).map(Value::from);
        let int = int.or_else(|_| row.try_get::<Option<i32>, _>(index).map(Value::from));
        int.unwrap_or_else(|_| row.get::<Option<String>, _>(index).into())
    };
    let object = |row: &PgRow| -> Value {
        let columns = row.columns().iter().enumerate();
        columns
            .map(|(i, c)| (c.name().to_owned(), cell(row, i)))
            .collect()
    };
    rows.iter().map(object).collect()
}

/// A null in the last column, so `Option` decodes both ways.
const DECODE_SQL: &str = "SELECT id, title, CASE WHEN id = 1 THEN 7 END AS owner \
    FROM todos WHERE id <= 2 ORDER BY id";
const TYPES_SQL: &str = "SELECT true AS b, 1.5::float4 AS f, \
    '2026-01-02T03:04:05.123456Z'::timestamptz AS t, \
    'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid AS u, '{\"a\": [1]}'::jsonb AS j, \
    'x'::varchar AS v, 3::int2 AS s, NULL::text AS n";

#[derive(sqlx::FromRow)]
struct Todo {
    id: i64,
    title: String,
    owner: Option<i32>,
}

/// Decodes rows the ways `sqlx` code does: tuples, a `FromRow` struct, a
/// scalar, and `Row::get` by index and by name.
async fn decode(axum::extract::State(state): axum::extract::State<State>) -> axum::Json<Value> {
    let pool = &state.pool;
    let tuples = reproit::sqlx::query_as::<_, (i64, String, Option<i32>)>(DECODE_SQL)
        .fetch_all(pool)
        .await
        .unwrap();
    let structs = reproit::sqlx::query_as::<_, Todo>(DECODE_SQL)
        .fetch_all(pool)
        .await
        .unwrap();
    let structs: Vec<_> = structs
        .into_iter()
        .map(|t| (t.id, t.title, t.owner))
        .collect();
    let count: i64 = reproit::sqlx::query_scalar("SELECT count(*) FROM todos WHERE id <= $1")
        .bind(2_i64)
        .fetch_one(pool)
        .await
        .unwrap();
    let mut arguments = reproit::sqlx::postgres::PgArguments::default();
    arguments.add(1_i64).unwrap();
    let with: Vec<(i64, String)> = reproit::sqlx::query_as_with::<_, _, _>(WITH_SQL, arguments)
        .fetch_all(pool)
        .await
        .unwrap();
    let row = reproit::sqlx::query(TYPES_SQL)
        .fetch_one(pool)
        .await
        .unwrap();
    let types = json!([
        row.get::<bool, _>(0),
        row.get::<f32, _>("f"),
        row.get::<chrono::DateTime<chrono::Utc>, _>("t")
            .to_rfc3339(),
        row.get::<uuid::Uuid, _>("u").to_string(),
        row.get::<Value, _>("j"),
        row.get::<String, _>("v"),
        row.try_get::<i16, _>(6).unwrap(),
        row.get::<Option<String>, _>("n"),
    ]);
    axum::Json(
        json!({ "tuples": tuples, "structs": structs, "count": count, "types": types,
        "with": with }),
    )
}

#[derive(sqlx::Type, Debug)]
#[sqlx(type_name = "mood", rename_all = "lowercase")]
enum Mood {
    Happy,
}

/// A column of a type of this database, which `sqlx` looks up in the catalog:
/// replay answers from the recorded types.
async fn mood(axum::extract::State(state): axum::extract::State<State>) -> String {
    let rows = reproit::sqlx::query(MOOD_SQL).fetch_all(&state.pool).await;
    format!("{:?}", rows.unwrap()[0].get::<Mood, _>("m"))
}

async fn list(axum::extract::State(state): axum::extract::State<State>) -> axum::Json<Value> {
    axum::Json(rows(&state, LIST_SQL).await)
}

async fn count(axum::extract::State(state): axum::extract::State<State>) -> axum::Json<Value> {
    axum::Json(rows(&state, "SELECT count(*) AS n FROM todos").await)
}

async fn join(axum::extract::State(state): axum::extract::State<State>) -> axum::Json<Value> {
    let joined = rows(&state, JOIN_SQL).await;
    let events = rows(&state, "SELECT note FROM audit.events").await;
    axum::Json(json!([joined, events]))
}

async fn token(
    axum::extract::State(state): axum::extract::State<State>,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> String {
    let row = reproit::sqlx::query(TOKEN_SQL)
        .bind(token)
        .fetch_one(&state.pool)
        .await;
    row.map_or_else(
        |error| error.to_string(),
        |row| row.get::<String, _>("note"),
    )
}

async fn cache(axum::extract::State(mut state): axum::extract::State<State>) -> String {
    let mut set = reproit::redis::cmd("SET");
    set.arg("seeded:key").arg("v1");
    set.execute(&mut state.redis).await.unwrap();
    let mut get = reproit::redis::cmd("GET");
    get.arg("seeded:key");
    get.query::<String>(&mut state.redis).await.unwrap()
}

/// Two `/wait` operations meet at the barrier only when they run at the same
/// time. One that runs alone gives up after 5 seconds.
async fn wait(axum::extract::State(state): axum::extract::State<State>) -> &'static str {
    static BARRIER: LazyLock<tokio::sync::Barrier> = LazyLock::new(|| tokio::sync::Barrier::new(2));
    rows(&state, "SELECT 1 AS one").await;
    match tokio::time::timeout(Duration::from_secs(5), BARRIER.wait()).await {
        Ok(_) => "met",
        Err(_) => "alone",
    }
}

#[test]
#[ignore = "the app process of origins_then_seeded_replay"]
fn app() {
    if std::env::var("SEEDED_APP").is_err() {
        return;
    }
    reproit::init_with_revision("abcdef0");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let url = reproit::env::var("DATABASE_URL").unwrap();
        let pool = reproit::sqlx::PgPool::connect(&url).await.unwrap();
        reproit::sqlx::raw_sql(MIGRATION)
            .execute(&pool)
            .await
            .unwrap();
        let redis = reproit::redis::Client::open(reproit::env::var("REDIS_URL").unwrap()).unwrap();
        let redis = redis.connection().await.unwrap();
        let router = Router::new()
            .route("/list", get(list))
            .route("/count", get(count))
            .route("/join", get(join))
            .route("/cache", get(cache))
            .route("/wait", get(wait))
            .route("/decode", get(decode))
            .route("/mood", get(mood))
            .route("/token/{token}", get(token))
            .with_state(State { pool, redis })
            .layer(reproit::Layer::new());
        reproit::serve(common::listen().await, router)
            .await
            .unwrap();
    });
}

/// A container that is removed when the test ends.
struct Container(String);

impl Container {
    fn start(args: &[&str]) -> Container {
        let output = Command::new("docker")
            .args(common::docker::owned(&["run", "--rm", "-d"]))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "docker run: {output:?}");
        Container(String::from_utf8(output.stdout).unwrap().trim().to_owned())
    }

    /// The host port that Docker chose for `port`.
    fn port(&self, port: &str) -> u16 {
        let output = Command::new("docker")
            .args(["port", &self.0, port])
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let first = text.lines().next().unwrap_or_default();
        first.rsplit(':').next().unwrap().parse().unwrap()
    }

    fn exec(&self, command: &[&str]) -> bool {
        Command::new("docker")
            .args(["exec", &self.0])
            .args(command)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn wait_until(&self, command: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.exec(command) {
            assert!(Instant::now() < deadline, "{command:?} never succeeded");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", &self.0])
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

/// Forwards each seeded stream of `server` to the TCP port of its store on
/// loopback, as the CLI does, and counts the streams.
fn forward(server: &ReplayServer, pg_port: u16, redis_port: u16) -> Arc<AtomicUsize> {
    let (streams, counted) = (Arc::new(AtomicUsize::new(0)), Limit::default());
    let count = Arc::clone(&streams);
    server.forward_seeded(Box::new(move |store, app, fault| {
        count.fetch_add(1, Ordering::Relaxed);
        let port = if store == Store::Postgres {
            pg_port
        } else {
            redis_port
        };
        let server = TcpStream::connect((common::docker::address().as_str(), port));
        let slot = counted.take();
        match (server, slot) {
            (Ok(server), Some(slot)) => pipe(app, server, slot, None).unwrap(),
            _ => fault.record(format!("cannot forward a {} stream", store.name())),
        }
    }));
    streams
}

fn spawn_app(dir: &Path, env: &[(&str, String)]) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "app", "--nocapture"])
        .current_dir(dir)
        .env("SEEDED_APP", "1")
        .env("REPROIT_REDACT_KEY", REDACT_KEY)
        .env("REPROIT_CONFIG", dir.join("reproit.toml"))
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    for (name, value) in env {
        command.env(name, value);
    }
    command.spawn().unwrap()
}

fn get_status(port: u16, path: &str) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            return response[9..12].parse().unwrap();
        }
        assert!(Instant::now() < deadline, "app did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_captures(dir: &Path, count: usize) -> Vec<Capture> {
    let deadline = Instant::now() + Duration::from_secs(20);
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

/// The recorded result of the database call whose SQL is `sql`.
fn recorded<'a>(captures: &'a [Capture], route: &str, sql: &str) -> &'a Value {
    let capture = captures.iter().find(|c| c.target.name == route).unwrap();
    let effect = capture
        .target
        .effects
        .iter()
        .find(|e| matches!(&e.call, Call::Database { sql: text, .. } if text == sql));
    &effect
        .unwrap_or_else(|| panic!("no {sql} in {route}"))
        .result()["ok"]
}

fn check_origins(captures: &[Capture]) {
    let list = recorded(captures, "GET /list", LIST_SQL);
    assert_eq!(
        list["origins"],
        json!([
            {"name": "id", "table": "todos", "column": "id"},
            {"name": "title", "table": "todos", "column": "title"},
        ])
    );
    let version = list["server_version_num"].as_i64().unwrap();
    assert!((170_000..180_000).contains(&version), "{version}");
    // The rows stay plain JSON objects, as before origins.
    assert_eq!(list["rows"][0], json!({"id": 1, "title": "write"}));
    let count = recorded(captures, "GET /count", "SELECT count(*) AS n FROM todos");
    assert_eq!(
        count["origins"],
        json!([{"name": "n", "table": null, "column": null}])
    );
    let joined = recorded(captures, "GET /join", JOIN_SQL);
    assert_eq!(
        joined["origins"],
        json!([
            {"name": "id", "table": "todos", "column": "id"},
            {"name": "title", "table": "todos", "column": "title"},
            {"name": "id", "table": "owners", "column": "id"},
            {"name": "name", "table": "owners", "column": "name"},
        ])
    );
    let events = recorded(captures, "GET /join", "SELECT note FROM audit.events");
    assert_eq!(
        events["origins"],
        json!([{"name": "note", "table": "audit.events", "column": "note"}])
    );
}

fn check_mood(captures: &[Capture]) {
    let capture = captures
        .iter()
        .find(|c| c.target.name == "GET /mood")
        .unwrap();
    assert_eq!(capture.replayability, Replayability::Complete);
    let result = recorded(captures, "GET /mood", MOOD_SQL);
    assert_eq!(result["rows"], json!([{"m": "happy"}]));
    let mood = json!({"oid": result["fields"][0]["dataTypeID"], "name": "mood", "kind": "enum",
        "labels": ["happy"]});
    assert_eq!(result["types"], json!([mood]));
    let body = serde_json::to_value(&capture.expected.body).unwrap();
    assert_eq!(body["text"], json!("Happy"), "{body}");
}

fn operation(base: &Operation, id: &str, path: &str) -> Operation {
    let mut operation = base.clone();
    operation.id = OperationId::try_from(id.to_owned()).unwrap();
    operation.name = format!("GET {path}");
    if let Input::Http { path: input, .. } = &mut operation.input {
        path.clone_into(input);
    }
    operation
}

fn body_text(operation: &reproit_record::Outcome) -> String {
    serde_json::to_string(&operation.body).unwrap()
}

/// Waits until the server has a seeded call that `matches`.
fn seeded_call(server: &ReplayServer, matches: impl Fn(&Call) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let calls = server.seeded_calls().calls;
        if let Some(call) = calls.iter().find(|c| matches(&c.call)) {
            return call.result.clone();
        }
        assert!(
            Instant::now() < deadline,
            "no such seeded call in {calls:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn origins_then_seeded_replay() {
    if !docker_available() {
        eprintln!("SKIPPED origins_then_seeded_replay: Docker is not available");
        return;
    }
    let postgres = Container::start(&[
        "-e",
        "POSTGRES_USER=reproit",
        "-e",
        "POSTGRES_DB=seeded",
        "-e",
        // Trust, as the seeded server of the CLI: replay does not have the
        // password that record used, because the capture masks it.
        "POSTGRES_HOST_AUTH_METHOD=trust",
        "-p",
        "127.0.0.1::5432",
        "postgres:17-alpine",
    ]);
    let redis = Container::start(&["-p", "127.0.0.1::6379", "redis:7-alpine"]);
    // The image's first start runs a server on its socket only, so a TCP
    // check waits for the real one.
    postgres.wait_until(&[
        "pg_isready",
        "-h",
        "127.0.0.1",
        "-U",
        "reproit",
        "-d",
        "seeded",
    ]);
    redis.wait_until(&["redis-cli", "ping"]);
    let (pg_port, redis_port) = (postgres.port("5432/tcp"), redis.port("6379/tcp"));
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path(), "[app]\nstart = \"x\"\n");
    let captures = record(dir.path(), pg_port, redis_port);
    check_origins(&captures);
    check_mood(&captures);
    let decoded = captures
        .iter()
        .find(|c| c.target.name == "GET /decode")
        .unwrap();
    check_decoded(decoded);
    plain_replay(dir.path(), decoded, "decode");
    let mood = captures.iter().find(|c| c.target.name == "GET /mood");
    plain_replay(dir.path(), mood.unwrap(), "mood");

    // A row that only the live database has.
    assert!(postgres.exec(&[
        "psql",
        "-U",
        "reproit",
        "-d",
        "seeded",
        "-c",
        "INSERT INTO todos VALUES (3, 'live', 1)",
    ]));
    let list = captures
        .iter()
        .find(|c| c.target.name == "GET /list")
        .unwrap();
    seeded_replay(dir.path(), list, (pg_port, redis_port));
}

fn record(dir: &Path, pg_port: u16, redis_port: u16) -> Vec<Capture> {
    let mut app = spawn_app(
        dir,
        &[
            (ENV_MODE, "record".into()),
            (
                "DATABASE_URL",
                format!(
                    "postgres://reproit:seeded-pw@{}:{pg_port}/seeded",
                    common::docker::address()
                ),
            ),
            (
                "REDIS_URL",
                format!("redis://{}:{redis_port}", common::docker::address()),
            ),
        ],
    );
    let port = common::app_port(dir, &mut app);
    for path in ["/list", "/count", "/join", "/cache", "/decode", "/mood"] {
        assert_eq!(get_status(port, path), 200, "{path}");
    }
    let captures = wait_for_captures(dir, 6);
    let _ = app.kill();
    let _ = app.wait();
    captures
}

/// Replays `/list` in a seeded process, then `/cache`, then two `/wait`
/// operations started together.
fn seeded_replay(dir: &Path, list: &Capture, (pg_port, redis_port): (u16, u16)) {
    let socket = dir.join("replay.sock");
    let server = ReplayServer::bind(&socket, "token".into(), Matcher::new(list)).unwrap();
    let streams = forward(&server, pg_port, redis_port);
    // The CLI writes the stand-ins after the seed, so the app starts without them.
    let stand_ins = dir.join("stand-ins.json");
    let mut app = spawn_app(
        dir,
        &[
            (ENV_MODE, "replay".into()),
            (ENV_SOCKET, socket.display().to_string()),
            (ENV_TOKEN, "token".into()),
            (ENV_SEEDED_STORES, "postgres,redis".into()),
            (ENV_SEEDED_DATABASE, "seeded".into()),
            (ENV_SEEDED_STAND_INS, stand_ins.display().to_string()),
        ],
    );
    let mut control = server.accept_control(Duration::from_secs(30)).unwrap();
    let ran = control.run(&list.target, Duration::from_secs(20)).unwrap();
    assert!(
        body_text(&ran.outcome).contains("live"),
        "{:?}",
        ran.outcome
    );
    let live = seeded_call(
        &server,
        |call| matches!(call, Call::Database { sql, .. } if sql == LIST_SQL),
    );
    assert_eq!(live["ok"]["rows"][2], json!({"id": 3, "title": "live"}));
    assert_eq!(live["ok"]["origins"][1]["table"], json!("todos"));
    // Migrations ran live at startup too.
    seeded_call(
        &server,
        |call| matches!(call, Call::Database { sql, .. } if sql == MIGRATION),
    );

    // Decision 325: the app binds the mask, and the seeded server gets its
    // stand-in, so the cast takes it. The seeded call keeps the mask.
    let stand_in = json!({ TOKEN_MASK: "00000000-0000-4000-8000-000000000001" });
    std::fs::write(&stand_ins, stand_in.to_string()).unwrap();
    let path = format!("/token/{TOKEN_MASK}");
    let ran = control.run(
        &operation(&list.target, "h899", &path),
        Duration::from_secs(20),
    );
    let ran = ran.unwrap();
    assert!(
        body_text(&ran.outcome).contains("reset"),
        "{:?}",
        ran.outcome
    );
    let read = |call: &Call| matches!(call, Call::Database { sql, .. } if sql == TOKEN_SQL);
    seeded_call(&server, read);
    let calls = server.seeded_calls().calls;
    let token = calls.iter().find(|c| read(&c.call)).map(|c| c.call.clone());
    let Some(Call::Database { params, .. }) = token else {
        panic!("no token read");
    };
    assert_eq!(params, vec![json!(TOKEN_MASK)]);

    let cache = operation(&list.target, "h900", "/cache");
    let ran = control.run(&cache, Duration::from_secs(20)).unwrap();
    assert!(body_text(&ran.outcome).contains("v1"), "{:?}", ran.outcome);
    let reply = seeded_call(
        &server,
        |call| matches!(call, Call::Cache { command, .. } if command == "GET"),
    );
    assert_eq!(reply, json!({"ok": "v1"}));

    // Two operations started together meet at the barrier. Run one after
    // the other, the first would give up alone after 5 seconds.
    let first = operation(&list.target, "h901", "/wait");
    let second = operation(&list.target, "h902", "/wait");
    control.start(&first).unwrap();
    control.start(&second).unwrap();
    for _ in 0..2 {
        let (id, ran) = control.next_outcome(Duration::from_secs(20)).unwrap();
        assert!(
            body_text(&ran.outcome).contains("met"),
            "{id}: {:?}",
            ran.outcome
        );
    }
    assert_eq!(server.divergence_since(0), None);
    // Every live call went through the channel.
    assert!(
        streams.load(Ordering::Relaxed) >= 2,
        "the app opened seeded streams"
    );
    assert_eq!(server.seeded_calls().fault, None);
    control.shutdown();
    let _ = app.wait();
}

/// Replays `/decode` from the capture alone: the rows come from the recording
/// and decode to the values that the live rows gave (trial 15).
/// What `/decode` gives in record mode: each form of a row.
fn check_decoded(capture: &Capture) {
    let expected = json!({
        "tuples": [[1, "write", 7], [2, "test", null]],
        "structs": [[1, "write", 7], [2, "test", null]],
        "count": 2,
        "types": [true, 1.5, "2026-01-02T03:04:05.123456+00:00",
            "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11", {"a": [1]}, "x", 3, null],
        "with": [[1, "write"]],
    });
    let with = capture
        .target
        .effects
        .iter()
        .find_map(|effect| match &effect.call {
            Call::Database { sql, params, .. } if sql == WITH_SQL => Some(params),
            _ => None,
        });
    assert_eq!(
        with,
        Some(&vec![json!(1)]),
        "query_as_with records its argument"
    );
    let recorded = serde_json::to_value(&capture.expected.body).unwrap();
    assert_eq!(recorded["value"], expected, "record mode");
}

/// Replays `capture` with no database: the app answers as in record mode.
fn plain_replay(dir: &Path, capture: &Capture, name: &str) {
    let socket = dir.join(format!("{name}.sock"));
    let server = ReplayServer::bind(&socket, "token".into(), Matcher::new(capture)).unwrap();
    let mut app = spawn_app(
        dir,
        &[
            (ENV_MODE, "replay".into()),
            (ENV_SOCKET, socket.display().to_string()),
            (ENV_TOKEN, "token".into()),
        ],
    );
    let mut control = server.accept_control(Duration::from_secs(30)).unwrap();
    let ran = control
        .run(&capture.target, Duration::from_secs(20))
        .unwrap();
    control.shutdown();
    let _ = app.wait();
    assert_eq!(server.divergence_since(0), None);
    let replayed = serde_json::to_value(&ran.outcome.body).unwrap();
    let recorded = serde_json::to_value(&capture.expected.body).unwrap();
    assert_eq!(replayed, recorded, "replay of {}", capture.target.name);
}
