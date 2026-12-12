//! `reproit init`: writes `reproit.toml`, for Rust `clippy.toml` (the ban list
//! that enforces complete capture) and `build.rs`, for TypeScript the register
//! import and the middleware. It makes the seal key pair and the mask key, runs
//! `init --check`, sets the lifecycle rule, and ends with the server secret.

use crate::stdout::{out, outln};
use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use reproit_engine::redact::REDACT_KEY;
use reproit_engine::sink::seal::{PRIVATE_KEY, PUBLIC_KEY, generate};
use reproit_record::config::{FILE_NAME, JsonPath, Sink, shown_url, toml_error};
use serde_json::{Value, json};

use crate::commands::{coverage, print, python, retention, rust_edits};
use crate::error::CliError;
use crate::key_file;

#[derive(clap::Args, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each one is a command-line flag"
)]
pub struct Args {
    /// A body field rule to redact, for example `$.phone`. Repeat it. The rules add to the defaults
    /// `$.email`, `$.password`, and `$.token`. Without it, init asks. Secret names (password,
    /// token, secret, and others) are redacted in any case.
    #[arg(long = "redact")]
    pub redact: Vec<String>,
    /// The project directory.
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
    /// Write nothing. List each dependency as hooked, out of the tested versions, or not hooked,
    /// and test the sink. Exits 1 on an unhooked dependency that does I/O or a failed sink step.
    /// Warns on file reads in app code, which replay does not record. Prints the bucket lifecycle
    /// rule of an s3, gcs, or azure sink.
    #[arg(long)]
    pub check: bool,
    /// Rust: print the code edits and change nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Ask nothing: apply the Rust code edits, and skip the questions for
    /// the sink and the redact rules.
    #[arg(long)]
    pub yes: bool,
    /// Where captures go: `s3://bucket/prefix`, `gs://bucket/prefix`,
    /// `azure://account/container/prefix`, or a directory. init writes it
    /// under `[sink]` in reproit.toml. Without it, init asks on a terminal.
    #[arg(long)]
    pub sink: Option<String>,
    /// Rust: depend on the SDK at this path instead of the git repository.
    #[arg(long)]
    pub sdk_path: Option<PathBuf>,
    /// Replace `[sink] public_key` with a new key pair. A new key file holds
    /// the new private key and the old ones, and replaces the old key file.
    /// The mask key does not change: its file moves beside the new key file.
    #[arg(long, conflicts_with_all = ["check", "sink", "redact"])]
    pub rotate_key: bool,
}

const DEFAULT_FIELDS: [&str; 3] = ["$.email", "$.password", "$.token"];

/// One ban per line: the raw call, the crate that must be a dependency for the path to resolve
/// (`crate/feature` when it needs a feature too), and the replacement. `init` rewrites the path,
/// except after `~`: that replacement has another signature, so the call needs a manual edit.
pub(crate) const RUST_BANS: &str = "\
std::time::SystemTime::now std reproit::time::now
std::time::Instant::now std ~reproit::time::Instant::now
std::env::var std reproit::env::var
std::env::var_os std ~reproit::env::var
std::thread::sleep std ~reproit::time::sleep
chrono::Utc::now chrono reproit::time::utc
chrono::Local::now chrono ~reproit::time::utc
tokio::time::sleep tokio reproit::time::sleep
tokio::time::timeout tokio reproit::time::timeout
tokio::time::interval tokio reproit::time::interval
tokio::time::Instant::now tokio ~reproit::time::Instant::now
tokio::spawn tokio reproit::spawn
tokio::task::spawn tokio reproit::spawn
tokio::net::TcpListener::bind tokio reproit::net::TcpListener::bind
uuid::Uuid::new_v4 uuid reproit::uuid::new_v4
rand::random rand ~reproit::rand::u64
rand::rng rand ~reproit::rand::fill
rand::thread_rng rand ~reproit::rand::fill
getrandom::fill getrandom ~reproit::rand::fill
sqlx::query sqlx reproit::sqlx::query
sqlx::query_as sqlx reproit::sqlx::query_as
sqlx::query_scalar sqlx reproit::sqlx::query_scalar
sqlx::query_with sqlx reproit::sqlx::query_with
sqlx::query_as_with sqlx reproit::sqlx::query_as_with
sqlx::query_scalar_with sqlx reproit::sqlx::query_scalar_with
sqlx::raw_sql sqlx reproit::sqlx::raw_sql
sqlx::Pool::connect sqlx reproit::sqlx::PgPool::connect
sqlx::pool::PoolOptions::connect sqlx reproit::sqlx::postgres::PgPoolOptions::connect
redis::Client::open redis reproit::redis::Client::open
redis::cmd redis reproit::redis::cmd
reqwest::Client::execute reqwest reproit::http::Client::execute
reqwest::RequestBuilder::send reqwest reproit::http::RequestBuilder::send
reqwest::get reqwest reproit::http::get
jsonwebtoken::encode jsonwebtoken reproit::crypto::encode
jsonwebtoken::decode jsonwebtoken reproit::crypto::decode
argon2::PasswordHasher::hash_password argon2 reproit::crypto::Argon2::hash_password
argon2::PasswordVerifier::verify_password argon2 reproit::crypto::Argon2::verify_password
axum::serve axum reproit::serve";

/// Banned types, in the same form. Each wrapper has the same methods, so a path rewrite also moves
/// the method calls that the ban list reports. The wrapper `PgArguments` keeps its values for the
/// call key. `PgRow` and `MySqlRow` are not banned: the wrapper returns them, so app code decodes
/// rows unchanged. The MySQL types need the `mysql` feature of `sqlx`.
pub(crate) const RUST_BANNED_TYPES: &str = "\
rand::rngs::OsRng rand ~reproit::rand::fill
rand::rngs::ThreadRng rand ~reproit::rand::fill
sqlx::Pool sqlx ~reproit::sqlx::PgPool
sqlx::PgPool sqlx reproit::sqlx::PgPool
sqlx::postgres::PgPoolOptions sqlx reproit::sqlx::postgres::PgPoolOptions
sqlx::postgres::PgArguments sqlx reproit::sqlx::postgres::PgArguments
sqlx::MySqlPool sqlx/mysql reproit::sqlx::MySqlPool
sqlx::mysql::MySqlPoolOptions sqlx/mysql reproit::sqlx::mysql::MySqlPoolOptions
sqlx::mysql::MySqlArguments sqlx/mysql reproit::sqlx::mysql::MySqlArguments
sqlx::mysql::MySqlQueryResult sqlx/mysql reproit::sqlx::mysql::MySqlQueryResult
sqlx::MySqlConnection sqlx/mysql reproit::sqlx::MySqlConnection
sqlx::PgConnection sqlx reproit::sqlx::PgConnection
sqlx::pool::PoolConnection sqlx reproit::sqlx::PoolConnection
sqlx::Transaction sqlx reproit::sqlx::Transaction
sqlx::Executor sqlx reproit::sqlx::Executor
sqlx::Error sqlx reproit::sqlx::Error
redis::Client redis reproit::redis::Client
redis::aio::MultiplexedConnection redis reproit::redis::aio::MultiplexedConnection
redis::RedisError redis reproit::redis::RedisError
reqwest::Client reqwest reproit::http::Client
reqwest::Response reqwest reproit::http::Response
reqwest::Error reqwest reproit::http::Error
jsonwebtoken::EncodingKey jsonwebtoken reproit::crypto::EncodingKey
jsonwebtoken::DecodingKey jsonwebtoken reproit::crypto::DecodingKey
jsonwebtoken::errors::Error jsonwebtoken reproit::crypto::Error
argon2::Argon2 argon2 reproit::crypto::Argon2";

pub(crate) const BUILD_RS: &str = r#"//! Embeds the git revision, so every capture names the build that made it.
//! Written by `reproit init`.

use std::process::Command;

// The build script runs at build time, not in the app, so it needs no hook.
#[allow(clippy::disallowed_methods)]
fn main() {
    // A build without git (a container image) passes the revision in.
    let revision = std::env::var("REPROIT_REVISION").unwrap_or_else(|_| {
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default()
    });
    println!("cargo:rerun-if-env-changed=REPROIT_REVISION");
    println!("cargo:rustc-env=REPROIT_REVISION={revision}");
    println!("cargo:rerun-if-env-changed=GIT_DIR");
}
"#;

pub fn run(args: &Args, json: bool, prompt: Prompt) -> Result<ExitCode, CliError> {
    if args.check {
        let mask_key = reproit_engine::redact::record_key().map(drop);
        return coverage::run(&args.dir, json, mask_key);
    }
    let keys = key_file::folder()?;
    if args.rotate_key {
        return rotate_key(&args.dir, &keys, json);
    }
    init(args, json, prompt, &keys)
}

fn init(args: &Args, json: bool, prompt: Prompt, keys: &Path) -> Result<ExitCode, CliError> {
    let dir = &args.dir;
    let manifest = dir.join("Cargo.toml");
    if manifest.is_file()
        && let Some(code) = rust_edits::run(args, &read(&manifest)?, json, prompt)?
    {
        return Ok(code);
    }
    let fields = redact_fields(&args.redact, !args.yes, prompt)?;
    let (start, mut written, mut notes) = if manifest.is_file() {
        init_rust(dir, &read(&manifest)?, &fields)?
    } else if dir.join("package.json").is_file() {
        init_node(dir, &read(&dir.join("package.json"))?, &fields)?
    } else if dir.join("pyproject.toml").is_file() {
        init_python(dir, &fields)?
    } else {
        return Err(coverage::no_project(dir));
    };
    written.extend(ignore_local_store(dir)?);
    let path = dir.join(FILE_NAME);
    let saved = add_key(&path, ask_sink(args, &path, prompt).as_deref(), keys)?;
    // A second run names the mask key file of the first run, when it exists.
    let find = |sink: Sink| key_file::find_mask_key(keys, sink.public_key.as_deref()?);
    let mask_file = saved.as_ref().map(|saved| saved.mask_key_file.clone());
    let mask_file = mask_file.or_else(|| sink_of(&path).ok().flatten().and_then(find));
    // An existing reproit.toml is the user's, with its own start command.
    if start.is_none() && written.iter().any(|path| path.ends_with(FILE_NAME)) {
        notes.push(NO_START);
    }
    let file = saved.as_ref().map(|saved| &saved.key_file);
    let report = json!({ "written": written, "start": start, "notes": notes, "key_file": file,
                         "redact_key_file": mask_file });
    if !json {
        let wrote = written.iter().map(|path| format!("wrote {path}"));
        for line in wrote.chain(notes.iter().map(ToString::to_string)) {
            outln!("{line}");
        }
        if let Some(file) = file {
            outln!("wrote {PUBLIC_KEY} in {FILE_NAME}. The SDK seals each capture to it.");
            outln!("{}", key_file::note(file));
        }
    }
    let key = saved.as_ref().map(|saved| saved.private_key.as_str());
    let mask = mask_file.as_deref().map(|file| (file, saved.is_some()));
    Ok(finish(dir, report, key, mask, json))
}

/// A new key pair in place of `[sink] public_key`. The CLI opens a capture
/// with any key it has, so the new key file also holds the old keys: those of
/// the old key file, or `REPROIT_PRIVATE_KEY` from before key files.
fn rotate_key(dir: &Path, keys: &Path, json: bool) -> Result<ExitCode, CliError> {
    let public_key = |text: &str| -> Result<Option<String>, CliError> {
        let sink = toml_table(text)?.remove("sink");
        Ok(sink.and_then(|sink| Some(sink.get("public_key")?.as_str()?.to_owned())))
    };
    let path = dir.join(FILE_NAME);
    let text = read(&path)?;
    let Some(old) = public_key(&text)? else {
        let why = format!("{FILE_NAME} has no {PUBLIC_KEY}: run reproit init first");
        return Err(CliError::Usage(why));
    };
    let (public, private) = generate();
    let text = text.replace(&old, &public);
    if public_key(&text)?.as_ref() != Some(&public) {
        let why = format!("cannot replace {PUBLIC_KEY} in {FILE_NAME}: make it a plain string");
        return Err(CliError::Config(why));
    }
    let old_file = key_file::find(keys, &old);
    let env_keys = || Ok(std::env::var(PRIVATE_KEY).unwrap_or_default());
    let old_keys = old_file.as_deref().map_or_else(env_keys, key_file::read)?;
    let file = key_file::save(keys, dir, &public, &format!("{private}\n{old_keys}"))?;
    write(&path, &text)?;
    // The mask key does not change. Its file moves to the name of the new
    // key file, so init finds it by the new public key.
    let old_mask = old_file.as_deref().map(key_file::mask_key_path);
    let mask = old_mask.filter(|old| old.is_file()).map(|old| {
        let new = key_file::mask_key_path(&file);
        std::fs::rename(&old, &new).map_err(|e| CliError::io(old.display(), &e))?;
        Ok::<_, CliError>(new)
    });
    let mask = mask.transpose()?;
    if let Some(old) = &old_file {
        std::fs::remove_file(old).map_err(|e| CliError::io(old.display(), &e))?;
    }
    let report = json!({ "key_file": file, "removed": old_file, "redact_key_file": mask });
    Ok(print(json, &report, |_| {
        outln!(
            "wrote a new {PUBLIC_KEY} in {FILE_NAME}. The SDK seals to it after the next deploy.\n\
             The new key file also holds the old keys. Remove an old key when the captures \
             sealed with it expire (retention_days).\n{}",
            key_file::note(&file)
        );
        if let Some(mask) = &mask {
            let mask = mask.display();
            outln!("The mask key does not change. Its file moved to:\n{mask}");
        }
    }))
}

/// Runs the checks, sets the lifecycle rule, and prints where the server
/// secret is, never the secret (decision 250). `mask`: the mask key file, and
/// whether this run made it. A check that cannot run is a note, not a failure.
fn finish(
    dir: &Path,
    mut report: Value,
    new_key: Option<&str>,
    mask: Option<(&Path, bool)>,
    json: bool,
) -> ExitCode {
    let (check, failed) = coverage::check(dir, json, new_key).unwrap_or_else(|error| {
        let error = format!("{error}. Fix it, then run reproit init --check");
        (json!({ "error": error }), false)
    });
    if let (false, Some(error)) = (json, check["error"].as_str()) {
        outln!("The check did not run: {error}");
    }
    report["check"] = check;
    report["lifecycle"] = retention::set(dir, json).unwrap_or_default();
    let _ = print(json, &report, |_| {
        if mask.is_none_or(|(_, new)| !new) {
            outln!(
                "The keys exist from an earlier init, so init changed no key. Its key file \
                 holds the private key. The server keeps its {REDACT_KEY}. \
                 For a new key pair, run reproit init --rotate-key."
            );
        }
        if let Some((file, _)) = mask {
            outln!("{}", key_file::mask_note(file));
        }
    });
    ExitCode::from(u8::from(failed))
}

/// Whether init can ask a person, from stdin. Tests pass `Never`: on Windows
/// a test process has a terminal as stdin, and init waited there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    Terminal,
    Never,
}

impl Prompt {
    pub fn of_stdin() -> Prompt {
        if std::io::stdin().is_terminal() {
            Prompt::Terminal
        } else {
            Prompt::Never
        }
    }

    /// Prints `question` and reads one line from the terminal. `None` when there is no one to ask.
    pub(crate) fn ask(self, question: &str) -> Option<Result<String, CliError>> {
        (self == Prompt::Terminal).then(|| {
            out!("{question}");
            let mut line = String::new();
            let read = std::io::stdin().lock().read_line(&mut line);
            read.map(|_| line).map_err(|e| CliError::io("stdin", &e))
        })
    }
}

/// The defaults and the given rules. A rule list that replaced the defaults
/// dropped `$.token`, and live tokens were stored (step 13 trial).
fn redact_fields(given: &[String], ask: bool, prompt: Prompt) -> Result<Vec<String>, CliError> {
    let mut more = given.to_vec();
    let defaults = DEFAULT_FIELDS.join(", ");
    let question = format!("More body fields to redact, besides {defaults}: ");
    if more.is_empty()
        && ask
        && let Some(line) = prompt.ask(&question)
    {
        let line = line.unwrap_or_default();
        let parts = line.split([',', ' ']);
        more = parts.filter(|f| !f.is_empty()).map(str::to_owned).collect();
    }
    more.retain(|f| !DEFAULT_FIELDS.contains(&f.as_str()));
    let mut fields = DEFAULT_FIELDS.map(str::to_owned).to_vec();
    fields.extend(more);
    for field in &fields {
        JsonPath::try_from(field.clone()).map_err(CliError::Usage)?;
    }
    Ok(fields)
}

const NO_START: &str = "reproit.toml has no start command: add start = \"<the command that \
                        starts your server>\" under [app]";

/// Without a sink url captures stay in `.reproit/captures/`, which a server
/// in a container loses, so the file shows where to set one.
const SINK_EXAMPLE: &str = "# Where captures go. Without url: .reproit/captures/ on this machine.\n\
                            [sink]\n\
                            # url = \"s3://bucket/app\"   # s3://, gs://, azure://, or a path\n\
                            # endpoint = \"http://minio:9000\"   # MinIO and other S3 stores\n\n";

/// A deploy with capture off fails at start, not in silence (decision 256).
const CAPTURE_REQUIRED: &str = "# The app does not start when it cannot capture. REPROIT_MODE=off\n\
                                # runs it without capture, for example in unit tests.\n\
                                [capture]\nrequired = true\n\n";

/// `reproit.toml`. Without a start command it has no `start` line, so the
/// user adds the right one instead of finding a wrong guess later.
fn config_text(build: Option<&str>, start: Option<&str>, fields: &[String]) -> String {
    let line = |key: &str, value: Option<&str>| match value {
        Some(value) => format!("{key} = {}\n", toml::Value::from(value)),
        None => String::new(),
    };
    let (build, start) = (line("build", build), line("start", start));
    let fields = toml::Value::from(fields.to_vec());
    format!(
        "[app]\n{build}{start}\n{CAPTURE_REQUIRED}{SINK_EXAMPLE}[compare]\nignore = []\n\n\
         [redact]\nfields = {fields}\n"
    )
}

/// The binary of `cargo build`: the single `[[bin]]`, or the package with `src/main.rs`.
fn rust_start(dir: &Path, manifest: &str) -> Result<Option<String>, CliError> {
    let table: toml::Table = toml::from_str(manifest)
        .map_err(|e| CliError::Usage(format!("Cargo.toml: {}", toml_error(manifest, &e))))?;
    let bins = table.get("bin").and_then(toml::Value::as_array);
    let name = match bins.map(Vec::as_slice) {
        Some([bin]) => bin.get("name"),
        None if dir.join("src/main.rs").is_file() => {
            table.get("package").and_then(|p| p.get("name"))
        }
        _ => None,
    };
    let name = name.and_then(toml::Value::as_str);
    Ok(name.map(|name| format!("./target/debug/{name}")))
}

/// `scripts.start`, then `node <main>`.
fn node_start(package: &Value) -> Option<String> {
    let script = package["scripts"]["start"].as_str().map(str::trim);
    let script = script.filter(|s| !s.is_empty()).map(str::to_owned);
    script.or_else(|| package["main"].as_str().map(|main| format!("node {main}")))
}

/// The entry file that gets the register import: `main`, or the first
/// JavaScript or TypeScript file the start command names.
fn node_entry(dir: &Path, package: &Value, start: Option<&str>) -> Option<String> {
    let script_files = start.unwrap_or_default().split_whitespace().filter(|word| {
        let extension = Path::new(word).extension().and_then(|e| e.to_str());
        matches!(extension, Some("js" | "mjs" | "cjs" | "ts" | "mts" | "cts"))
    });
    let mut candidates = package["main"].as_str().into_iter().chain(script_files);
    let entry = candidates.find(|file| dir.join(file).is_file());
    entry.map(str::to_owned)
}

/// New key files: the private key file, its private key, and the mask key file.
#[derive(Debug, PartialEq, Eq)]
struct Saved {
    key_file: PathBuf,
    private_key: String,
    mask_key_file: PathBuf,
}

/// The start command, the files written, and notes for the user.
type Init = (Option<String>, Vec<String>, Vec<&'static str>);

fn init_rust(dir: &Path, manifest: &str, fields: &[String]) -> Result<Init, CliError> {
    let start = rust_start(dir, manifest)?;
    let config = config_text(Some("cargo build"), start.as_deref(), fields);
    let mut written = Vec::from_iter(write_new(&dir.join(FILE_NAME), &config)?);
    written.extend(ci(dir, include_str!("init/ci-rust.yml"))?);
    let clippy = clippy_toml(manifest, rust_edits::uses_mysql_pool(dir));
    written.extend(write_new(&dir.join("clippy.toml"), &clippy)?);
    written.extend(write_new(&dir.join("build.rs"), BUILD_RS)?);
    // aws-lc aborts a process now and then where its CPU Jitter self-test fails, as on a
    // Windows VM. With this, it takes its entropy from the system (decision 350).
    let mut cargo_config = "[env]\nAWS_LC_SYS_NO_JITTER_ENTROPY = \"1\"\n".to_owned();
    if has_dependency(manifest, "sqlx") {
        cargo_config += "# Build sqlx query macros without a database.\nSQLX_OFFLINE = \"true\"\n";
    }
    written.extend(write_new(&dir.join(".cargo/config.toml"), &cargo_config)?);
    Ok((start, written, Vec::new()))
}

/// The rows of a ban table as [path, crate, replacement].
pub(crate) fn bans(table: &str) -> impl Iterator<Item = [&str; 3]> {
    let lines = table.lines();
    lines.filter_map(|line| line.split_whitespace().collect::<Vec<_>>().try_into().ok())
}

/// The ban list, limited to crates the app depends on: clippy rejects a path
/// it cannot resolve. A `sqlx/mysql` ban needs the `mysql` feature, or
/// `mysql_pool` for a member that takes `sqlx` features from its workspace.
pub fn clippy_toml(manifest: &str, mysql_pool: bool) -> String {
    let entry = |[path, _, to]: [&str; 3]| {
        let to = to.trim_start_matches('~');
        format!("  {{ path = \"{path}\", reason = \"use {to}, so Repro It records it\" }},\n")
    };
    let present = |ban: &[&str; 3]| {
        let (krate, feature) = ban[1].split_once('/').unwrap_or((ban[1], ""));
        let featured = feature.is_empty() || mysql_pool || has_feature(manifest, krate, feature);
        krate == "std" || has_dependency(manifest, krate) && featured
    };
    let entries = |table| bans(table).filter(present).map(entry).collect::<String>();
    let (methods, types) = (entries(RUST_BANS), entries(RUST_BANNED_TYPES));
    format!(
        "# Written by `reproit init`. Every call from outside the process must go\n\
         # through a Repro It hook, so capture is complete.\n\
         disallowed-methods = [\n{methods}]\ndisallowed-types = [\n{types}]\n"
    )
}

fn init_node(dir: &Path, package: &str, fields: &[String]) -> Result<Init, CliError> {
    let value: Value =
        serde_json::from_str(package).map_err(|e| CliError::Usage(format!("package.json: {e}")))?;
    let start = node_start(&value);
    let config = config_text(None, start.as_deref(), fields);
    let mut written = Vec::from_iter(write_new(&dir.join(FILE_NAME), &config)?);
    written.extend(ci(dir, include_str!("init/ci-node.yml"))?);
    let Some(entry) = node_entry(dir, &value, start.as_deref()) else {
        let note = "add import \"@reproit/sdk/register\" as the first line of your entry file";
        return Ok((start, written, vec![note]));
    };
    let source = read(&dir.join(&entry))?;
    let mut updated = source.clone();
    if !source.contains(REGISTER) {
        updated = format!("import \"{REGISTER}\";\n{source}");
    }
    let depends = |f: &&Framework| value["dependencies"].get(f.package).is_some();
    let used = || FRAMEWORKS.iter().filter(depends);
    // An app that depends on two frameworks gets the middleware of the one it creates.
    let mut notes = Vec::new();
    match used().find_map(|f| with_middleware(&updated, f)) {
        Some(text) => updated = text,
        None => notes = used().map(|f| f.note).collect(),
    }
    if updated != source {
        write(&dir.join(&entry), &updated)?;
        written.push(entry);
    }
    Ok((start, written, notes))
}

/// A Python app starts through the SDK runner, so no source changes.
fn init_python(dir: &Path, fields: &[String]) -> Result<Init, CliError> {
    let start = python::start(dir);
    let config = config_text(None, start.as_deref(), fields);
    let mut written = Vec::from_iter(write_new(&dir.join(FILE_NAME), &config)?);
    written.extend(ci(dir, include_str!("init/ci-python.yml"))?);
    let mut notes = python::NOTES.to_vec();
    if !read(&dir.join("pyproject.toml"))?.contains("reproit-sdk") {
        notes.push(python::ADD_SDK);
    }
    Ok((start, written, notes))
}

const REGISTER: &str = "@reproit/sdk/register";
const IMPORT_SDK: &str = "import * as reproit from \"@reproit/sdk\"";

/// The middleware init adds for a framework in package.json `dependencies`.
struct Framework {
    package: &'static str,
    /// The calls that create the app.
    makers: &'static [&'static str],
    call: &'static str,
    note: &'static str,
}

/// The SDK reads the request body as the parser receives it, so the
/// middleware goes right after the app is created, before any body parser.
const FRAMEWORKS: [Framework; 2] = [
    Framework {
        package: "express",
        makers: &["express("],
        call: "{app}.use(reproit.express());",
        note: "add app.use(reproit.express()); right after the line that creates the Express \
               app, and import * as reproit from \"@reproit/sdk\"; after the register import",
    },
    Framework {
        package: "fastify",
        makers: &["Fastify(", "fastify("],
        call: "await {app}.register(reproit.fastify);",
        note: "add await app.register(reproit.fastify); right after the line that creates the \
               Fastify app, and import * as reproit from \"@reproit/sdk\"; after the register \
               import",
    },
];

/// The entry with the SDK import and the middleware after the one statement that creates the app.
/// Unchanged when the middleware is there. `None` when there is not exactly one such statement.
fn with_middleware(source: &str, framework: &Framework) -> Option<String> {
    let (_, marker) = framework.call.split_once('(')?;
    if source.contains(marker.trim_end_matches(')')) {
        return Some(source.to_owned());
    }
    let mut lines: Vec<String> = source.split_inclusive('\n').map(str::to_owned).collect();
    let app = |(i, line): (usize, &String)| Some((i, app_name(line, framework.makers)?));
    let found: Vec<_> = lines.iter().enumerate().filter_map(app).collect();
    let [(start, ref name)] = found[..] else {
        return None;
    };
    // The statement ends on the line that closes its parentheses.
    let (mut opened, mut closed) = (0, 0);
    let end = start
        + lines[start..].iter().position(|line| {
            opened += line.matches('(').count();
            closed += line.matches(')').count();
            closed >= opened
        })?;
    if !lines[end].ends_with('\n') {
        lines[end].push('\n');
    }
    let indent = lines[start].len() - lines[start].trim_start().len();
    let call = framework.call.replace("{app}", name);
    lines.insert(end + 1, format!("{}{call}\n", &lines[start][..indent]));
    if !source.contains(IMPORT_SDK) {
        let register = lines.iter().position(|line| line.contains(REGISTER));
        lines.insert(register.map_or(0, |i| i + 1), format!("{IMPORT_SDK};\n"));
    }
    Some(lines.concat())
}

/// The name `app` in `const app = express();`, `let app: T = Fastify({`, or
/// `export const app = ...`, when the line calls one of `makers`.
fn app_name(line: &str, makers: &[&str]) -> Option<String> {
    let (declared, value) = line.split_once('=')?;
    if !makers.iter().any(|m| value.trim_start().starts_with(m)) {
        return None;
    }
    let declared = declared.trim().trim_start_matches("export ");
    let keywords = ["const ", "let ", "var "];
    let name = keywords.iter().find_map(|k| declared.strip_prefix(k))?;
    let name = name.split(':').next()?.trim();
    let identifier = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    (!name.is_empty() && name.chars().all(identifier)).then(|| name.to_owned())
}

fn ignore_local_store(dir: &Path) -> Result<Vec<String>, CliError> {
    let path = dir.join(".gitignore");
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    if current.lines().any(|line| line.trim() == ".reproit/") {
        return Ok(Vec::new());
    }
    let open_line = !current.is_empty() && !current.ends_with('\n');
    let separator = if open_line { "\n" } else { "" };
    write(&path, &format!("{current}{separator}.reproit/\n"))?;
    Ok(vec![".gitignore".into()])
}

/// Adds a public key and the given sink URL under `[sink]` when the config has none. The private
/// key goes to a new file in `keys` before the config names the public key. The result must parse,
/// so a bad edit is never written. It is read as TOML: the file may still lack a start command.
fn add_key(path: &Path, url: Option<&str>, keys: &Path) -> Result<Option<Saved>, CliError> {
    let text = read(path)?;
    let sink = toml_table(&text)?.remove("sink");
    let set = |key: &str| sink.as_ref().and_then(|sink| sink.get(key)).cloned();
    let mut new = Vec::new();
    match (url, set("url")) {
        (Some(url), Some(set)) if set.as_str() != Some(url) => {
            let set = set.as_str().map_or_else(|| set.to_string(), shown_url);
            let why = format!("{FILE_NAME} sets [sink] url = {set:?} already: change it there");
            return Err(CliError::Usage(why));
        }
        (Some(url), None) => new.push(sink_lines(url)?),
        _ => {}
    }
    let pair = set("public_key").is_none().then(generate);
    if let Some((public, _)) = &pair {
        new.insert(0, format!("public_key = \"{public}\"\n"));
    }
    if new.is_empty() {
        return Ok(None);
    }
    let mut lines: Vec<String> = text.lines().map(|line| format!("{line}\n")).collect();
    let at = lines.iter().position(|line| line.trim() == "[sink]");
    let at = at.unwrap_or_else(|| {
        lines.push("\n[sink]\n".into());
        lines.len() - 1
    });
    lines.insert(at + 1, new.concat());
    let text = lines.concat();
    toml_table(&text)?;
    let dir = path.parent().unwrap_or(path);
    let save = |(public, private_key): (String, String)| {
        let key_file = key_file::save(keys, dir, &public, &private_key)?;
        // The mask key goes with a new key pair, so a second run keeps the
        // masks. No config names the key file yet: a failed write removes it.
        let mask_key = new_mask_key().and_then(|mask| key_file::save_mask_key(&key_file, &mask));
        let mask_key_file = mask_key.inspect_err(|_| drop(std::fs::remove_file(&key_file)))?;
        Ok::<_, CliError>(Saved {
            key_file,
            private_key,
            mask_key_file,
        })
    };
    let saved = pair.map(save).transpose()?;
    write(path, &text).map(|()| saved)
}

fn toml_table(text: &str) -> Result<toml::Table, CliError> {
    toml::from_str(text).map_err(|e| CliError::Config(toml_error(text, &e)))
}

/// The `url` line of a sink URL, checked as `[sink]` checks it.
fn sink_lines(url: &str) -> Result<String, CliError> {
    let lines = format!("url = {}\n", toml::Value::from(url));
    let sink: Sink = toml::from_str(&lines).map_err(|e| CliError::Usage(toml_error(&lines, &e)))?;
    sink.check().map_err(|e| CliError::Usage(e.to_string()))?;
    Ok(lines)
}

/// The checked `[sink]` of reproit.toml, also when `[app]` lacks a start
/// command. `None` without the file or a `[sink]`.
pub fn sink_of(path: &Path) -> Result<Option<Sink>, String> {
    let invalid = |e: &dyn std::fmt::Display| format!("{} [sink]: {e}", path.display());
    let sink = sink_table(path)?.map(toml::Value::try_into::<Sink>);
    let sink = sink.transpose().map_err(|e| invalid(&e))?;
    if let Some(sink) = &sink {
        sink.check().map_err(|e| invalid(&e))?;
    }
    Ok(sink)
}

fn sink_table(path: &Path) -> Result<Option<toml::Value>, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    let table: Result<toml::Table, _> = toml::from_str(&text);
    let mut table = table.map_err(|e| format!("{}: {}", path.display(), toml_error(&text, &e)))?;
    Ok(table.remove("sink"))
}

/// The `--sink` URL, or the answer on a terminal when reproit.toml sets no
/// sink URL yet. `None` keeps captures in `.reproit/`.
fn ask_sink(args: &Args, path: &Path, prompt: Prompt) -> Option<String> {
    let sink = sink_table(path).ok().flatten();
    if args.sink.is_some() || args.yes || sink.is_some_and(|sink| sink.get("url").is_some()) {
        return args.sink.clone();
    }
    let line = prompt.ask(
        "Where do captures go? s3://bucket/prefix, gs://bucket/prefix, \
         azure://account/container/prefix, or a directory. Empty keeps them in .reproit/: ",
    )?;
    Some(line.unwrap_or_default().trim().to_owned()).filter(|url| !url.is_empty())
}

/// 32 random bytes as hex, as `openssl rand -hex 32` makes them.
fn new_mask_key() -> Result<String, CliError> {
    let mut key = [0_u8; 32];
    getrandom::fill(&mut key).map_err(|e| CliError::Config(format!("no OS randomness: {e}")))?;
    Ok(hex::encode(key))
}

/// The CI job that runs the kept checks, with the CLI of this version (decision 433).
fn ci(dir: &Path, template: &str) -> Result<Option<String>, CliError> {
    let text = template.replace("{version}", env!("REPROIT_BUILD_VERSION"));
    write_new(&dir.join(".github/workflows/reproit-check.yml"), &text)
}

/// Writes a new file only, so init never overwrites the user's work.
fn write_new(path: &Path, text: &str) -> Result<Option<String>, CliError> {
    if path.exists() {
        return Ok(None);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CliError::io(parent.display(), &e))?;
    }
    write(path, text).map(|()| Some(path.display().to_string()))
}

fn read(path: &Path) -> Result<String, CliError> {
    std::fs::read_to_string(path).map_err(|e| CliError::io(path.display(), &e))
}

pub(crate) fn write(path: &Path, text: &str) -> Result<(), CliError> {
    std::fs::write(path, text).map_err(|e| CliError::io(path.display(), &e))
}

/// True when the manifest turns on `feature` of `krate`, in its dependencies
/// or in the dependencies of its workspace.
pub(crate) fn has_feature(manifest: &str, krate: &str, feature: &str) -> bool {
    let table: toml::Table = toml::from_str(manifest).unwrap_or_default();
    let workspace = table.get("workspace").and_then(|w| w.get("dependencies"));
    let entries = [table.get("dependencies"), workspace].into_iter().flatten();
    let features = entries.filter_map(|d| d.get(krate)?.get("features")?.as_array());
    features.flatten().any(|f| f.as_str() == Some(feature))
}

/// A crate in the manifest's dependency tables, by line prefix. Never fails on user input.
pub(crate) fn has_dependency(manifest: &str, krate: &str) -> bool {
    let declares = |r: &str| r.trim_start().starts_with('=') || r.starts_with(".workspace");
    let mut lines = manifest.lines();
    lines.any(|line| line.trim().strip_prefix(krate).is_some_and(declares))
}

#[cfg(test)]
mod tests;
