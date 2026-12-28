//! A replay must make no connection to a live backend that only a `.env` file names, also when
//! the app loads the file over its environment. A local listener stands for the live server.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use reproit_cli::project::Project;
use reproit_record::{Body, Call, Effect, PgStep, Reply};
use serde_json::Value;

mod common;
use common::{edit_config, failed_capture, reproit, text};

#[derive(Clone, Copy, PartialEq)]
enum Lang {
    Node,
    Python,
}
const LANGS: [Lang; 2] = [Lang::Node, Lang::Python];

fn python() -> &'static str {
    static PYTHON: OnceLock<String> = OnceLock::new();
    PYTHON.get_or_init(|| {
        let code = "import sys; print(sys.executable)";
        let out = Command::new("uv").args(["run", "--no-project", "python", "-c", code]).output();
        let out = out.expect("these tests need uv");
        assert!(out.status.success(), "uv finds no Python");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    })
}

/// The live server. It counts each connection that reaches it.
struct Live(TcpListener);

impl Live {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(listener)
    }

    fn address(&self) -> String {
        self.0.local_addr().unwrap().to_string()
    }

    fn url(&self, scheme: &str) -> String {
        format!("{scheme}://live:s3cret@{}/app", self.address())
    }

    fn connections(&self) -> usize {
        let mut count = 0;
        loop {
            match self.0.accept() {
                Ok(_) => count += 1,
                Err(err) if err.kind() == ErrorKind::WouldBlock => return count,
                Err(err) => panic!("{err}"),
            }
        }
    }
}

/// A project in a folder with a space, whose app is a script of `lang`.
struct App {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    id: String,
}

impl App {
    async fn new(lang: Lang, postgres: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("my app");
        std::fs::create_dir(&dir).unwrap();
        let (program, script, source) = match lang {
            Lang::Node => ("node", "app.mjs", include_str!("env_file/app.mjs")),
            Lang::Python => (python(), "app.py", include_str!("env_file/app.py")),
        };
        std::fs::write(dir.join(script), source).unwrap();
        assert!(reproit(&dir, &[], &["init", "--", program, script]).status.success());
        let project = Project::at(dir.clone()).unwrap();
        let mut capture = failed_capture(1_797_166_490_000, None);
        if postgres {
            let step = PgStep {
                sql: "SELECT 1".into(),
                params: Vec::new(),
                execute: true,
                messages: String::new(),
            };
            let reply = Reply::Postgres { wire: Body::default() };
            capture.effects = vec![Effect::new(Call::Postgres { steps: vec![step] }, reply)];
        }
        project.store.save(&capture).await.unwrap();
        Self { id: capture.id.to_string(), dir, _tmp: tmp }
    }

    /// Replays with `file` as `.env` and returns what the app saw.
    fn replay(&self, file: &str, connect: &str, seen: &str, env: &[(&str, &str)]) -> Value {
        std::fs::write(self.dir.join(".env"), file).unwrap();
        let _ = std::fs::remove_file(self.dir.join("seen.json"));
        let env = [&[("T_CONNECT", connect), ("T_SEEN", seen)][..], env].concat();
        let out = reproit(&self.dir, &env, &[&self.id, "--json"]);
        let said = text(&out);
        assert!(!said.contains("s3cret"), "a value from .env was printed: {said}");
        assert_eq!(std::fs::read_to_string(self.dir.join(".env")).unwrap(), file, ".env changed");
        let saw = std::fs::read_to_string(self.dir.join("seen.json"));
        serde_json::from_str(&saw.unwrap_or_else(|_| panic!("the app did not run: {said}")))
            .unwrap()
    }
}

const OVERRIDE: (&str, &str) = ("T_OVERRIDE", "1");
const PLAIN: (&str, &str) = ("T_OVERRIDE", "0");

/// Replays both apps with a `.env` that names only `name`, and counts the live connections.
async fn live_connections(name: &str, scheme: &str, postgres: bool, mode: (&str, &str)) {
    let (mut total, mut reached) = (Vec::new(), Vec::new());
    for lang in LANGS {
        let (live, app) = (Live::new(), App::new(lang, postgres).await);
        let value = if scheme.is_empty() { live.address() } else { live.url(scheme) };
        let saw = app.replay(&format!("{name}={value}\n"), name, name, &[mode]);
        total.push(live.connections());
        let got = saw[name].as_str().unwrap_or_default();
        reached.push(got.is_empty() || got.contains(&live.address()));
    }
    assert_eq!(total, [0, 0], "live connections of the Node and Python app to {name}");
    assert_eq!(reached, [false, false], "{name}: an app got no value or the live address");
}

#[tokio::test]
async fn a_used_postgres_with_a_plain_loader_stays_offline() {
    live_connections("DATABASE_URL", "postgresql", true, PLAIN).await;
}

#[tokio::test]
async fn an_unused_postgres_with_a_plain_loader_stays_offline() {
    live_connections("DATABASE_URL", "postgresql", false, PLAIN).await;
}

#[tokio::test]
async fn a_used_postgres_with_an_override_loader_stays_offline() {
    live_connections("DATABASE_URL", "postgresql", true, OVERRIDE).await;
}

#[tokio::test]
async fn an_unused_postgres_with_an_override_loader_stays_offline() {
    live_connections("DATABASE_URL", "postgresql", false, OVERRIDE).await;
}

#[tokio::test]
async fn redis_with_a_plain_loader_stays_offline() {
    live_connections("REDIS_URL", "redis", false, PLAIN).await;
}

#[tokio::test]
async fn redis_with_an_override_loader_stays_offline() {
    live_connections("REDIS_URL", "redis", false, OVERRIDE).await;
}

#[tokio::test]
async fn kafka_brokers_with_a_plain_loader_stay_offline() {
    live_connections("KAFKA_BROKERS", "", false, PLAIN).await;
}

#[tokio::test]
async fn kafka_brokers_with_an_override_loader_stay_offline() {
    live_connections("KAFKA_BROKERS", "", false, OVERRIDE).await;
}

#[tokio::test]
async fn a_nats_url_with_an_override_loader_stays_offline() {
    live_connections("NATS_URL", "nats", false, OVERRIDE).await;
}

#[tokio::test]
async fn a_queue_variable_with_an_override_loader_stays_offline() {
    live_connections("QUEUE_URL", "redis", false, OVERRIDE).await;
}

/// pydantic-settings takes a name in any case.
#[tokio::test]
async fn a_lowercase_name_stays_offline() {
    live_connections("database_url", "postgresql", false, PLAIN).await;
    live_connections("database_url", "postgresql", true, OVERRIDE).await;
}

/// Comments, quotes, a value over two lines, a BOM, and CRLF must reach the app as written.
#[tokio::test]
async fn the_other_lines_of_the_file_reach_the_app_unchanged() {
    for lang in LANGS {
        let (live, app) = (Live::new(), App::new(lang, false).await);
        let url = live.url("postgresql");
        let others = [
            "\u{feff}# DATABASE_URL=comment \"\r\n",
            "GREETING=\"hello # here\" # note\r\n",
            "KEY='first\r\nDATABASE_URL=in-a-key\r\nlast'\r\n",
            "export WIDE=gr\u{fc}n=1\r\n",
        ]
        .concat();
        let file = format!("{others}export DATABASE_URL = \"{url}\" # db\r\nAFTER=1");
        let saw = app.replay(&file, "DATABASE_URL", "GREETING,AFTER", &[OVERRIDE]);
        assert_eq!(live.connections(), 0);
        assert_eq!((&saw["GREETING"], &saw["AFTER"]), (&"hello # here".into(), &"1".into()));
        assert_eq!(saw["same"], true, "each way to read gives one text");
        let read = saw["text"].as_str().unwrap();
        let rest = read.strip_prefix(&others).unwrap_or_else(|| panic!("changed: {read:?}"));
        assert!(rest.starts_with("export DATABASE_URL = "), "{rest:?}");
        assert!(rest.ends_with(" # db\r\nAFTER=1") && !rest.contains(&url), "{rest:?}");
    }
}

/// With nothing in `.env` that replay controls, the app gets no guard.
#[tokio::test]
async fn a_file_with_no_backend_variable_adds_no_guard() {
    for (lang, name) in [(Lang::Node, "NODE_OPTIONS"), (Lang::Python, "PYTHONPATH")] {
        let app = App::new(lang, false).await;
        let saw = app.replay("A=1\nDATABASE_URL=\n", "NONE", &format!("{name},A"), &[OVERRIDE]);
        assert_eq!(saw[name].as_str().unwrap_or_default(), std::env::var(name).unwrap_or_default());
        assert_eq!(saw["text"], "A=1\nDATABASE_URL=\n");
    }
}

/// A `SQLite` file is no server, so the app keeps it.
#[tokio::test]
async fn an_unused_sqlite_url_stays_as_it_is() {
    let app = App::new(Lang::Node, false).await;
    let saw = app.replay("DATABASE_URL=sqlite:///x.db\n", "T", "DATABASE_URL", &[PLAIN]);
    assert_eq!(saw["DATABASE_URL"], "sqlite:///x.db");
}

/// Node reads `--env-file` and `process.loadEnvFile` itself, and keeps a variable that is set.
#[tokio::test]
async fn the_env_file_loaders_of_node_keep_the_replay_url() {
    for flag in ["--env-file=.env", "--require=./load.cjs"] {
        let (live, app) = (Live::new(), App::new(Lang::Node, false).await);
        std::fs::write(app.dir.join("load.cjs"), "process.loadEnvFile('.env');\n").unwrap();
        edit_config(&app.dir, r#""node", "#, &format!(r#""node", "{flag}", "#));
        let file = format!("DATABASE_URL={}\n", live.url("postgresql"));
        let saw = app.replay(&file, "DATABASE_URL", "DATABASE_URL", &[PLAIN]);
        assert_eq!(live.connections(), 0, "{flag}");
        assert!(!saw["DATABASE_URL"].as_str().unwrap().contains(&live.address()), "{flag}");
    }
}

/// The `--require` of the user stays, next to the guard.
#[tokio::test]
async fn inherited_node_options_still_apply() {
    let (live, app) = (Live::new(), App::new(Lang::Node, false).await);
    let preload = app.dir.join("pre.cjs");
    std::fs::write(&preload, "process.env.T_PRE = 'yes';\n").unwrap();
    let options = format!("--require \"{}\"", slashes(&preload));
    let file = format!("DATABASE_URL={}\n", live.url("postgresql"));
    let env = [OVERRIDE, ("NODE_OPTIONS", options.as_str())];
    let saw = app.replay(&file, "DATABASE_URL", "T_PRE", &env);
    assert_eq!(live.connections(), 0);
    assert_eq!(saw["T_PRE"], "yes");
}

/// The `PYTHONPATH` and the `sitecustomize` of the user stay, next to the guard.
#[tokio::test]
async fn an_inherited_python_path_and_sitecustomize_still_apply() {
    let (live, app) = (Live::new(), App::new(Lang::Python, false).await);
    let own = app.dir.join("own");
    std::fs::create_dir(&own).unwrap();
    let site = "import os\nos.environ['T_SITE'] = 'yes'\n";
    std::fs::write(own.join("sitecustomize.py"), site).unwrap();
    let file = format!("DATABASE_URL={}\n", live.url("postgresql"));
    let env = [OVERRIDE, ("PYTHONPATH", own.to_str().unwrap())];
    let saw = app.replay(&file, "DATABASE_URL", "T_SITE,PYTHONPATH", &env);
    assert_eq!(live.connections(), 0);
    assert_eq!(saw["T_SITE"], "yes");
    assert!(saw["PYTHONPATH"].as_str().unwrap().contains(own.to_str().unwrap()));
}

/// The app must not run without the guard when `reproit` cannot write it.
#[tokio::test]
async fn a_guard_that_cannot_be_written_stops_the_replay() {
    let (live, app) = (Live::new(), App::new(Lang::Node, false).await);
    std::fs::write(app.dir.join("taken"), "").unwrap();
    edit_config(&app.dir, "[app]", "[store]\ncache_dir = \"taken\"\n\n[app]");
    let file = format!("DATABASE_URL={}\n", live.url("postgresql"));
    std::fs::write(app.dir.join(".env"), file).unwrap();
    let out = reproit(&app.dir, &[("T_CONNECT", "A"), ("T_SEEN", "A")], &[&app.id]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("guard for .env"), "{}", text(&out));
    assert!(!app.dir.join("seen.json").exists());
    assert_eq!(live.connections(), 0);
}

/// Node takes forward slashes on each system, and `NODE_OPTIONS` reads a backslash as an escape.
fn slashes(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}
