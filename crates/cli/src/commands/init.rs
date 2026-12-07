//! `reproit init`: writes `reproit.toml`, and for Rust `clippy.toml` (the
//! ban list that makes the compiler enforce complete capture) and `build.rs`.
//! For TypeScript it adds the register import and the middleware. It makes
//! the seal key pair and the mask key, runs the checks of `init --check`, sets
//! the bucket lifecycle rule, and ends with the one secret for the server.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use reproit_engine::redact::REDACT_KEY;
use reproit_engine::sink::seal::{PRIVATE_KEY, PUBLIC_KEY, generate};
use reproit_record::config::{FILE_NAME, JsonPath, Sink, shown_url, toml_error};
use serde_json::{Value, json};

use crate::commands::{coverage, print, retention, rust_edits};
use crate::error::CliError;
use crate::key_file;

#[derive(clap::Args, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each one is a command-line flag"
)]
pub struct Args {
    /// A body field rule to redact, for example `$.phone`. Repeat it. The
    /// rules add to the defaults `$.email`, `$.password`, and `$.token`.
    /// Without it, init asks. Secret names (password, token, secret, and
    /// others) are redacted in any case.
    #[arg(long = "redact")]
    pub redact: Vec<String>,
    /// The project directory.
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
    /// Write nothing. List each dependency as hooked, out of the tested
    /// versions, or not hooked, and test the sink. Exits 1 on an unhooked
    /// dependency that does I/O or a failed sink step. Warns on file reads
    /// in app code, which replay does not record. Prints the bucket
    /// lifecycle rule of an s3, gcs, or azure sink.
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

/// One ban per line: the raw call, the crate that must be a dependency for
/// the path to resolve (`crate/feature` when it needs a feature too), and
/// the replacement. `init` rewrites the path to the
/// replacement, except after `~`: that replacement has another signature, so
/// the call needs a manual edit.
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

/// Banned types, in the same form. The `sqlx`, `redis`, `reqwest`, and crypto
/// types have wrappers with the same methods, so a path rewrite also moves the
/// method calls that the ban list reports. The wrapper `PgArguments` keeps its
/// values for the call key, which the binary `sqlx` type hides.
/// `sqlx::postgres::PgRow` and `sqlx::mysql::MySqlRow` are not banned: the
/// wrapper returns those types, so app code decodes rows unchanged. The
/// MySQL types exist only with the `mysql` feature of `sqlx`.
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

/// `init` with its key files in `keys`.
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
    } else {
        let reason = format!("{} has no Cargo.toml or package.json", dir.display());
        return Err(CliError::Usage(reason));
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
            println!("{line}");
        }
        if let Some(file) = file {
            println!("wrote {PUBLIC_KEY} in {FILE_NAME}. The SDK seals each capture to it.");
            println!("{}", key_file::note(file));
        }
    }
    let key = saved.as_ref().map(|saved| saved.private_key.as_str());
    let mask = mask_file.as_deref().map(|file| (file, saved.is_some()));
    Ok(finish(dir, report, key, mask, json))
}

/// A new key pair in place of `[sink] public_key`. The SDK seals only to the
/// newest key, and the CLI opens a capture with any key it has, so the new
/// key file also holds the old keys: those of the old key file, or
/// `REPROIT_PRIVATE_KEY` for a project from before key files.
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
    let old_keys = match &old_file {
        Some(file) => key_file::read(file)?,
        None => std::env::var(PRIVATE_KEY).unwrap_or_default(),
    };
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
        println!(
            "wrote a new {PUBLIC_KEY} in {FILE_NAME}. The SDK seals to it after the next deploy.\n\
             The new key file also holds the old keys. Remove an old key when the captures \
             sealed with it expire (retention_days).\n{}",
            key_file::note(&file)
        );
        if let Some(mask) = &mask {
            let mask = mask.display();
            println!("The mask key does not change. Its file moved to:\n{mask}");
        }
    }))
}

/// Runs the checks, sets the lifecycle rule, and prints where the server
/// secret is, never the secret (decision 250). `mask` is the mask key file,
/// and whether this run made it. A check that cannot run (no lockfile yet) is
/// a note, not a failure.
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
        println!("The check did not run: {error}");
    }
    report["check"] = check;
    report["lifecycle"] = retention::set(dir, json).unwrap_or_default();
    let _ = print(json, &report, |_| {
        if mask.is_none_or(|(_, new)| !new) {
            println!(
                "The keys exist from an earlier init, so init changed no key. Its key file \
                 holds the private key. The server keeps its {REDACT_KEY}. \
                 For a new key pair, run reproit init --rotate-key."
            );
        }
        if let Some((file, _)) = mask {
            println!("{}", key_file::mask_note(file));
        }
    });
    ExitCode::from(u8::from(failed))
}

/// Whether init can ask a person. `main` decides it once from stdin. Tests
/// pass `Never`: on Windows a test process with a console has a terminal as
/// stdin, and init waited there for an answer.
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

    /// Prints `question` and reads one line from the terminal. `None` when
    /// there is no one to ask.
    pub(crate) fn ask(self, question: &str) -> Option<Result<String, CliError>> {
        (self == Prompt::Terminal).then(|| {
            print!("{question}");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let read = std::io::stdin().lock().read_line(&mut line);
            read.map_err(|e| CliError::io("stdin", &e))?;
            Ok(line)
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

/// The binary that `cargo build` makes: the single `[[bin]]`, or the package
/// when it has `src/main.rs`. `None` when the manifest names no single binary.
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

/// New key files: the private key file, the private key in it, and the mask
/// key file.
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
    let clippy = clippy_toml(manifest, rust_edits::uses_mysql_pool(dir));
    written.extend(write_new(&dir.join("clippy.toml"), &clippy)?);
    written.extend(write_new(&dir.join("build.rs"), BUILD_RS)?);
    if has_dependency(manifest, "sqlx") {
        let cargo_config = "[env]\n# Build sqlx query macros without a database.\n\
                            SQLX_OFFLINE = \"true\"\n";
        written.extend(write_new(&dir.join(".cargo/config.toml"), cargo_config)?);
    }
    Ok((start, written, Vec::new()))
}

/// The rows of a ban table as [path, crate, replacement].
pub(crate) fn bans(table: &str) -> impl Iterator<Item = [&str; 3]> {
    let lines = table.lines();
    lines.filter_map(|line| line.split_whitespace().collect::<Vec<_>>().try_into().ok())
}

/// The ban list, limited to crates the app depends on: clippy rejects a path
/// it cannot resolve. A `sqlx/mysql` ban needs the `mysql` feature in the
/// manifest, or `mysql_pool` when the app names `MySqlPool`, for a member
/// that takes the features of `sqlx` from its workspace.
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

/// The entry with the SDK import and the middleware after the one statement
/// that creates the app. Unchanged when the middleware is there. `None` when
/// there is not exactly one such statement.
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
    let value = value.trim_start();
    if !makers.iter().any(|maker| value.starts_with(maker)) {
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

/// Adds a new public key under `[sink]` when the config has none, and the
/// sink URL when it is given and the config has none. The private key goes to
/// a new file in `keys` before the config names the public key. Returns the
/// file and the private key. The result must parse, so a bad edit is never
/// written. The file may still lack a start command, so it is read as TOML.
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
        // masks. No config names the new key file yet, so a failed mask key
        // write removes it.
        let mask_key = new_mask_key().and_then(|mask| key_file::save_mask_key(&key_file, &mask));
        let mask_key_file = mask_key.inspect_err(|_| drop(std::fs::remove_file(&key_file)))?;
        Ok::<_, CliError>(Saved {
            key_file,
            private_key,
            mask_key_file,
        })
    };
    let saved = pair.map(save).transpose()?;
    write(path, &text)?;
    Ok(saved)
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
    let has_url = sink.is_some_and(|sink| sink.get("url").is_some());
    if args.sink.is_some() || args.yes || has_url {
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

/// Writes a file only when it does not exist yet, so init never overwrites
/// the user's work.
fn write_new(path: &Path, text: &str) -> Result<Option<String>, CliError> {
    if path.exists() {
        return Ok(None);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CliError::io(parent.display(), &e))?;
    }
    write(path, text)?;
    Ok(Some(path.display().to_string()))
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
    let Ok(table) = toml::from_str::<toml::Table>(manifest) else {
        return false;
    };
    let workspace = table.get("workspace").and_then(|w| w.get("dependencies"));
    let entries = [table.get("dependencies"), workspace].into_iter().flatten();
    let features = entries.filter_map(|d| d.get(krate)?.get("features")?.as_array());
    features.flatten().any(|f| f.as_str() == Some(feature))
}

/// A crate in the manifest's dependency tables, by line prefix. The manifest
/// is user input, so this only reads names and never fails.
pub(crate) fn has_dependency(manifest: &str, krate: &str) -> bool {
    let declares = |r: &str| r.trim_start().starts_with('=') || r.starts_with(".workspace");
    let mut lines = manifest.lines();
    lines.any(|line| line.trim().strip_prefix(krate).is_some_and(declares))
}

#[cfg(test)]
mod tests {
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
}
