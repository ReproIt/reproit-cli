use super::*;
use reproit_record::config::{Config, SinkLocation};

#[test]
fn every_ban_has_a_path_a_crate_and_a_replacement() {
    for table in [RUST_BANS, RUST_BANNED_TYPES] {
        assert_eq!(bans(table).count(), table.lines().count());
    }
    assert_eq!(bans(RUST_BANS).count(), 38);
    assert_eq!(bans(RUST_BANNED_TYPES).count(), 26);
}

#[test]
fn clippy_bans_only_present_crates() {
    let manifest = "[dependencies]\ntokio = \"1\"\nuuid = { version = \"1\" }\n";
    let toml = clippy_toml(manifest, false);
    assert!(toml.contains("tokio::spawn"));
    assert!(toml.contains("uuid::Uuid::new_v4"));
    assert!(toml.contains("std::env::var"));
    assert!(!toml.contains("sqlx::query"));
}

#[test]
fn mysql_types_are_banned_only_with_the_mysql_feature_of_sqlx() {
    let postgres = "[dependencies]\nsqlx = { version = \"0.8\", features = [\"postgres\"] }\n";
    let mysql = postgres.replace("\"postgres\"", "\"postgres\", \"mysql\"");
    assert!(clippy_toml(postgres, false).contains("\"sqlx::PgPool\""));
    assert!(!clippy_toml(postgres, false).contains("MySql"));
    let toml = clippy_toml(&mysql, false);
    assert!(toml.contains("\"sqlx::MySqlPool\""));
    assert!(toml.contains("\"sqlx::mysql::MySqlArguments\""));
    let workspace = "[workspace.dependencies.sqlx]\nversion = \"0.8\"\nfeatures = [\"mysql\"]\n\
        [dependencies]\nsqlx.workspace = true\n";
    assert!(has_feature(workspace, "sqlx", "mysql"));
    assert!(clippy_toml(workspace, false).contains("sqlx::MySqlPool"));
    // A member that takes its features from the workspace and names
    // `MySqlPool`.
    let member = "[dependencies]\nsqlx = { workspace = true }\n";
    assert!(!clippy_toml(member, false).contains("MySqlPool"));
    assert!(clippy_toml(member, true).contains("sqlx::MySqlPool"));
    assert!(!clippy_toml("[dependencies]\ntokio = \"1\"\n", true).contains("MySqlPool"));
}

#[test]
fn the_rust_start_command_comes_from_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let start = |manifest: &str| rust_start(dir.path(), manifest).unwrap();
    let package = "[package]\nname = \"todo\"\n[dependencies]\nname = \"1\"\n";
    // No src/main.rs: the package builds no binary.
    assert_eq!(start(package), None);
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src").join("main.rs"), "fn main() {}").unwrap();
    assert_eq!(start(package).as_deref(), Some("./target/debug/todo"));
    let one_bin = "[package]\nname = \"todo\"\n[[bin]]\nname = \"server\"\n";
    assert_eq!(start(one_bin).as_deref(), Some("./target/debug/server"));
    let two_bins = format!("{one_bin}[[bin]]\nname = \"worker\"\n");
    assert_eq!(start(&two_bins), None);
    assert_eq!(start("[workspace]\nmembers = [\"a\"]\n"), None);
    assert!(rust_start(dir.path(), "[package\n").is_err());
}

#[test]
fn the_node_start_command_comes_from_package_json() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.js"), "").unwrap();
    let both: Value =
        json!({ "main": "lib/index.js", "scripts": { "start": "node --enable-x app.js" } });
    assert_eq!(node_start(&both).as_deref(), Some("node --enable-x app.js"));
    // `main` does not exist, so the file the start script names gets the import.
    let entry = node_entry(dir.path(), &both, node_start(&both).as_deref());
    assert_eq!(entry.as_deref(), Some("app.js"));
    let main = json!({ "main": "app.js", "scripts": { "start": " " } });
    assert_eq!(node_start(&main).as_deref(), Some("node app.js"));
    let neither = json!({ "scripts": { "test": "node --test" } });
    assert_eq!(node_start(&neither), None);
    assert_eq!(node_entry(dir.path(), &neither, None), None);
}

/// Regression (decision 211): on Windows this test read the real stdin,
/// which a console makes a terminal, and waited in `ask`. With
/// `Prompt::Never` and `yes: false`, init asks nothing.
#[test]
fn init_writes_no_start_when_the_project_names_none() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("package.json"), r#"{"name": "app"}"#).unwrap();
    let args = Args {
        redact: vec!["$.email".into()],
        dir: dir.path().to_owned(),
        check: false,
        dry_run: false,
        yes: false,
        sdk_path: None,
        sink: None,
        rotate_key: false,
    };
    let keys = tempfile::tempdir().unwrap();
    let code = init(&args, true, Prompt::Never, keys.path()).unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    let config = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
    assert!(
        config.starts_with("[app]\n\n# The app does not start"),
        "{config}"
    );
    let with_start = config.replace("[app]\n", "[app]\nstart = \"node app.js\"\n");
    let parsed = Config::parse(&with_start, "t").unwrap();
    assert!(parsed.capture.required, "a new project asks for capture");
    let sink = parsed.sink.unwrap();
    let public_key = sink.public_key.clone().unwrap();
    assert!(config.contains(&format!("[sink]\npublic_key = \"{public_key}\"\n# url")));
    assert_eq!(
        sink.location().unwrap(),
        SinkLocation::Dir(".reproit".into())
    );
    assert_eq!(
        config_text(Some("cargo build"), Some("./target/debug/a \"b\""), &[]),
        format!(
            "[app]\nbuild = \"cargo build\"\nstart = './target/debug/a \"b\"'\n\n\
             {CAPTURE_REQUIRED}{SINK_EXAMPLE}[compare]\nignore = []\n\n[redact]\nfields = []\n"
        )
    );
}

#[test]
fn init_adds_one_key_pair_and_keeps_an_existing_public_key() {
    let (dir, keys) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = dir.path().join(FILE_NAME);
    let add_key = |path: &Path| add_key(path, None, keys.path());
    // The private key is in the key file, and nowhere else.
    let open = |saved: Saved| {
        let (file, private) = (saved.key_file, saved.private_key);
        let mask = std::fs::read_to_string(&saved.mask_key_file).unwrap();
        assert!(mask.len() == 64 && mask.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(saved.mask_key_file, file.with_extension("redact-key"));
        reproit_engine::sink::seal::Opener::parse(Some(&private)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("{private}\n")
        );
        assert!(file.starts_with(keys.path()));
        assert!(
            !std::fs::read_to_string(dir.path().join(FILE_NAME))
                .unwrap()
                .contains(&private)
        );
    };
    std::fs::write(&path, "[app]\nstart = \"x\"\n[sink]\nurl = \"c\"").unwrap();
    open(add_key(&path).unwrap().unwrap());
    let config = Config::load(&path).unwrap();
    let sink = config.sink.unwrap();
    let public_key = sink.public_key.unwrap();
    assert!(public_key.starts_with("age1pq1"));
    assert!(key_file::find(keys.path(), &public_key).is_some());
    assert_eq!(sink.url, "c");
    assert_eq!(add_key(&path).unwrap(), None, "a second run keeps the key");

    std::fs::write(&path, "[app]\nstart = \"x\"\n").unwrap();
    open(add_key(&path).unwrap().unwrap());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("[app]\nstart = \"x\"\n\n[sink]\npublic_key = \"age1pq1"));
    std::fs::write(&path, "[app\n").unwrap();
    assert!(add_key(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[app\n");
}

/// Regression (step 13 adoption trial): `--redact` replaced the defaults,
/// so `$.token` was dropped and live JWTs were stored.
#[test]
fn redact_rules_add_to_the_defaults() {
    let given = ["$.phone".to_owned(), "$.email".to_owned()];
    assert_eq!(
        redact_fields(&given, false, Prompt::Never).unwrap(),
        ["$.email", "$.password", "$.token", "$.phone"]
    );
    assert!(redact_fields(&["email".to_owned()], false, Prompt::Never).is_err());
    // With no one to ask, the defaults stay, and stdin is never read.
    let defaults = redact_fields(&[], true, Prompt::Never).unwrap();
    assert_eq!(defaults, DEFAULT_FIELDS);
}

/// Runs init on a project with `dependencies` and `server.js`, and
/// returns the entry it left and the notes.
fn init_entry(dependencies: &Value, entry: &str) -> (String, Vec<&'static str>) {
    let dir = tempfile::tempdir().unwrap();
    let package = json!({ "main": "server.js", "dependencies": dependencies });
    let package = package.to_string();
    std::fs::write(dir.path().join("server.js"), entry).unwrap();
    let (_, _, notes) = init_node(dir.path(), &package, &[]).unwrap();
    (
        std::fs::read_to_string(dir.path().join("server.js")).unwrap(),
        notes,
    )
}

#[test]
fn init_adds_the_express_middleware_right_after_the_app_is_created() {
    let entry = "import express from \"express\";\n\nconst app = express();\n\
                 app.use(express.json());\n";
    let (entry, notes) = init_entry(&json!({ "express": "^5.1.0" }), entry);
    assert_eq!(
        entry,
        "import \"@reproit/sdk/register\";\nimport * as reproit from \"@reproit/sdk\";\n\
         import express from \"express\";\n\nconst app = express();\n\
         app.use(reproit.express());\napp.use(express.json());\n"
    );
    assert_eq!(notes, [] as [&str; 0]);
}

#[test]
fn init_adds_the_fastify_plugin_after_a_creation_over_several_lines() {
    let entry = "import \"@reproit/sdk/register\";\nimport Fastify from \"fastify\";\n\n\
                 async function main() {\n  const server: FastifyInstance = Fastify({\n    \
                 logger: true,\n  });\n  server.get(\"/\", () => \"ok\");\n}";
    let (dependencies, express) = (json!({ "fastify": "5", "express": "5" }), "express(");
    let (entry, notes) = init_entry(&dependencies, entry);
    assert_eq!(
        entry,
        "import \"@reproit/sdk/register\";\nimport * as reproit from \"@reproit/sdk\";\n\
         import Fastify from \"fastify\";\n\nasync function main() {\n  \
         const server: FastifyInstance = Fastify({\n    logger: true,\n  });\n  \
         await server.register(reproit.fastify);\n  server.get(\"/\", () => \"ok\");\n}"
    );
    assert!(notes.is_empty() && !entry.contains(express));
}

#[test]
fn init_never_adds_the_middleware_twice() {
    let entry = "import \"@reproit/sdk/register\";\nimport * as reproit from \"@reproit/sdk\";\n\
                 const app = express();\napp.use(reproit.express());\n";
    let (once, notes) = init_entry(&json!({ "express": "5" }), entry);
    assert_eq!((once.as_str(), notes), (entry, Vec::new()));
}

#[test]
fn init_writes_no_middleware_without_exactly_one_app_creation() {
    let (express, fastify) = (json!({ "express": "5" }), json!({ "fastify": "5" }));
    let none = "import { app } from \"./app.js\";\napp.listen(3000);\n";
    let (entry, notes) = init_entry(&express, none);
    assert_eq!(entry, format!("import \"@reproit/sdk/register\";\n{none}"));
    assert_eq!(notes, [FRAMEWORKS[0].note]);
    let two = "const a = Fastify();\nconst b = fastify();\n";
    let (entry, notes) = init_entry(&fastify, two);
    assert!(!entry.contains("reproit.fastify") && notes == [FRAMEWORKS[1].note]);
    let unclosed = "const app = express(\n";
    assert!(!init_entry(&express, unclosed).0.contains("reproit.express"));
    let (entry, notes) = init_entry(&json!({ "koa": "2" }), none);
    assert!(!entry.contains("@reproit/sdk\"") && notes.is_empty());
}

/// Regression (decision 433): trial 70 kept a check, and no CI job ran it,
/// because init gave no CI job. Init now writes one for each kind of project,
/// with no secret, and never overwrites the user's own.
#[test]
fn init_writes_a_ci_job_that_runs_the_kept_checks_with_no_secret() {
    let projects = [
        ("package.json", r#"{"name": "app"}"#, "npx reproit check"),
        (
            "pyproject.toml",
            "[project]\nname = \"app\"\n",
            "uv run reproit check",
        ),
        (
            "Cargo.toml",
            "[package]\nname = \"app\"\n",
            "\n      - run: reproit check",
        ),
    ];
    for (manifest, text, run) in projects {
        let (dir, keys) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(dir.path().join(manifest), text).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        let args = Args {
            redact: Vec::new(),
            dir: dir.path().to_owned(),
            check: false,
            dry_run: false,
            yes: true,
            sdk_path: None,
            sink: None,
            rotate_key: false,
        };
        // A Rust project first gets its code edits, which need cargo: the job is the same.
        let run_init = || match manifest {
            "Cargo.toml" => init_rust(dir.path(), text, &[]).map(drop),
            _ => init(&args, true, Prompt::Never, keys.path()).map(drop),
        };
        run_init().unwrap();
        let path = dir.path().join(".github/workflows/reproit-check.yml");
        let job = std::fs::read_to_string(&path).unwrap();
        assert!(job.contains(run), "{manifest}: {job}");
        assert!(
            !job.contains("secrets.") && !job.contains("{version}"),
            "{job}"
        );
        if manifest != "package.json" {
            let pinned = format!("@reproit/sdk@{}\n", env!("REPROIT_BUILD_VERSION"));
            assert!(job.contains(&pinned), "{manifest}: {job}");
        }
        std::fs::write(&path, "mine").unwrap();
        run_init().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
    }
}
