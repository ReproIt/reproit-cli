//! `reproit init`: detects the framework and writes `reproit.toml`. For Rust
//! it also writes `clippy.toml` (the ban list that makes the compiler enforce
//! complete capture), `build.rs` (the git revision), and offline `sqlx`
//! builds. For TypeScript it adds the register import and the middleware of
//! the framework. It lists the dependencies it knows the SDK does not hook.
//! For an `s3`, `gcs`, or `azure` sink it prints the bucket lifecycle rule
//! that expires captures.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use reproit_engine::sink::seal::{PRIVATE_KEY, PUBLIC_KEY, generate};
use reproit_record::config::{Config, FILE_NAME, JsonPath, Sink, SinkLocation};
use reproit_record::limits::RETENTION_DAYS_MAX;
use serde_json::{Value, json};

use crate::commands::{coverage, print, rust_edits};
use crate::error::CliError;

#[derive(clap::Args, Debug)]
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
    /// Rust: apply the code edits without asking.
    #[arg(long)]
    pub yes: bool,
    /// Rust: depend on the SDK at this path instead of the git repository.
    #[arg(long)]
    pub sdk_path: Option<PathBuf>,
}

const DEFAULT_FIELDS: [&str; 3] = ["$.email", "$.password", "$.token"];

/// One ban per line: the raw call, the crate that must be a dependency for
/// the path to resolve, and the replacement. `init` rewrites the path to the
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
/// method calls that the ban list reports.
pub(crate) const RUST_BANNED_TYPES: &str = "\
rand::rngs::OsRng rand ~reproit::rand::fill
rand::rngs::ThreadRng rand ~reproit::rand::fill
sqlx::Pool sqlx ~reproit::sqlx::PgPool
sqlx::PgPool sqlx reproit::sqlx::PgPool
sqlx::postgres::PgPoolOptions sqlx reproit::sqlx::postgres::PgPoolOptions
sqlx::postgres::PgRow sqlx reproit::sqlx::postgres::PgRow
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

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    if args.check {
        return coverage::run(&args.dir, json);
    }
    let dir = &args.dir;
    if dir.join("Cargo.toml").is_file() {
        let manifest = read(&dir.join("Cargo.toml"))?;
        if let Some(code) = rust_edits::run(args, &manifest, json)? {
            return Ok(code);
        }
    }
    let compat = coverage::compat();
    let fields = redact_fields(&args.redact)?;
    let ((start, mut written, mut notes), unhooked) = if dir.join("Cargo.toml").is_file() {
        let manifest = read(&dir.join("Cargo.toml"))?;
        let unhooked = dependencies_in(&manifest, &compat.rust.unhooked_io);
        (init_rust(dir, &manifest, &fields)?, unhooked)
    } else if dir.join("package.json").is_file() {
        let package = read(&dir.join("package.json"))?;
        let unhooked = dependencies_in(&package, &compat.node.unhooked_io);
        (init_node(dir, &package, &fields)?, unhooked)
    } else {
        let reason = format!("{} has no Cargo.toml or package.json", dir.display());
        return Err(CliError::Usage(reason));
    };
    written.extend(ignore_local_store(dir)?);
    let private_key = add_key(&dir.join(FILE_NAME))?;
    // An existing reproit.toml is the user's, with its own start command.
    if start.is_none() && written.iter().any(|path| path.ends_with(FILE_NAME)) {
        notes.push(NO_START);
    }
    notes.push(REDACT_KEY);
    let config = Config::load(&dir.join(FILE_NAME)).ok();
    let rule = config.and_then(|config| config.sink.as_ref().and_then(lifecycle));
    let report = json!({
        "written": written, "start": start, "notes": notes, "unhooked": unhooked,
        "lifecycle": rule.as_ref().map(|(rule, apply)| json!({ "rule": rule, "apply": apply })),
        "private_key": private_key,
    });
    Ok(print(json, &report, |_| {
        if let Some((rule, apply)) = &rule {
            print_lifecycle(rule, apply);
        }
        let why = "does I/O that Repro It does not record. Replay reports it as diverged";
        let wrote = written.iter().map(|path| format!("wrote {path}"));
        let notes = notes.iter().map(ToString::to_string);
        let warnings = unhooked.iter().map(|name| format!("warning: {name} {why}"));
        for line in wrote.chain(notes).chain(warnings) {
            println!("{line}");
        }
        if let Some(key) = &private_key {
            println!(
                "wrote {PUBLIC_KEY} in {FILE_NAME}. The SDK seals each capture to it.\n\
                 The private key opens the captures. It is shown only now and is not saved:\n\
                 export {PRIVATE_KEY}='{key}'\n\
                 Keep it in a secret store and in the CI secret {PRIVATE_KEY}. Never commit it."
            );
        }
    }))
}

/// Prints the bucket rules of `lifecycle` and how to apply them.
pub fn print_lifecycle(rule: &Value, apply: &str) {
    let rule = serde_json::to_string_pretty(rule).unwrap_or_default();
    println!(
        "Lifecycle rule for the sink bucket. Save it as reproit-lifecycle.json:\n{rule}\n\
         Apply it with: {apply}\nThis replaces the rules the bucket has. Merge them \
         first. triaged/ holds the failures of open triage groups. When a group is fixed \
         or ignored, they move back to captures/ and expire."
    );
}

/// The bucket rules, and the command that applies them: `captures/`
/// expires after the retention days, and `triaged/` (open triage groups) and
/// the `subjects/` index after the most days. `None` for `dir`, which uses
/// `reproit prune`.
pub fn lifecycle(sink: &Sink) -> Option<(Value, String)> {
    let (days, most) = (sink.retention_days(), RETENTION_DAYS_MAX);
    let under = |p: &str, dir: &str| format!("{p}/{dir}").trim_start_matches('/').to_owned();
    let held = ["triaged/", "subjects/"];
    let file = "reproit-lifecycle.json";
    match sink.location().ok()? {
        SinkLocation::S3 { bucket, prefix } => {
            let rule = |dir: &str, days| {
                json!({ "ID": format!("reproit-{}", dir.trim_end_matches('/')), "Status": "Enabled",
                    "Filter": { "Prefix": under(&prefix, dir) }, "Expiration": { "Days": days } })
            };
            let rules = [
                rule("captures/", days),
                rule(held[0], most),
                rule(held[1], most),
            ];
            let apply = format!(
                "aws s3api put-bucket-lifecycle-configuration --bucket {bucket} \
                 --lifecycle-configuration file://{file}"
            );
            Some((json!({ "Rules": rules }), apply))
        }
        SinkLocation::Gcs { bucket, prefix } => {
            let rule = |dirs: &[&str], days| {
                let dirs: Vec<String> = dirs.iter().map(|dir| under(&prefix, dir)).collect();
                json!({ "action": { "type": "Delete" },
                    "condition": { "age": days, "matchesPrefix": dirs } })
            };
            let rules = json!({ "rule": [rule(&["captures/"], days), rule(&held, most)] });
            let apply =
                format!("gcloud storage buckets update gs://{bucket} --lifecycle-file={file}");
            Some((rules, apply))
        }
        SinkLocation::Azure {
            account,
            container,
            prefix,
        } => {
            let rule = |name: &str, dirs: &[&str], days| {
                let dirs: Vec<String> = dirs
                    .iter()
                    .map(|dir| format!("{container}/{}", under(&prefix, dir)))
                    .collect();
                json!({ "enabled": true, "name": name, "type": "Lifecycle", "definition": {
                    "actions": { "baseBlob": { "delete": { "daysAfterModificationGreaterThan": days } } },
                    "filters": { "blobTypes": ["blockBlob"], "prefixMatch": dirs } } })
            };
            let rules = [
                rule("reproit-captures", &["captures/"], days),
                rule("reproit-held", &held, most),
            ];
            let apply = format!(
                "az storage account management-policy create --account-name {account} \
                 --resource-group <group> --policy @{file}"
            );
            Some((json!({ "rules": rules }), apply))
        }
        SinkLocation::Dir(_) | SinkLocation::Cloud => None,
    }
}

/// The defaults and the given rules. A rule list that replaced the defaults
/// dropped `$.token`, and live tokens were stored (step 13 trial).
fn redact_fields(given: &[String]) -> Result<Vec<String>, CliError> {
    let mut more = given.to_vec();
    if more.is_empty() && std::io::stdin().is_terminal() {
        print!(
            "More body fields to redact, besides {}: ",
            DEFAULT_FIELDS.join(", ")
        );
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
        let parts = line.split([',', ' ']);
        more = parts.filter(|f| !f.is_empty()).map(str::to_owned).collect();
    }
    let mut fields = DEFAULT_FIELDS.map(str::to_owned).to_vec();
    fields.extend(
        more.into_iter()
            .filter(|f| !DEFAULT_FIELDS.contains(&f.as_str())),
    );
    for field in &fields {
        JsonPath::try_from(field.clone()).map_err(CliError::Usage)?;
    }
    Ok(fields)
}

const REDACT_KEY: &str = "Set REPROIT_REDACT_KEY in the app's environment to a random secret of \
                          32 or more bytes, kept out of the sink and the repository. Without it, \
                          masks use a key per process, and `reproit remove --subject` cannot \
                          find a person's captures";

const NO_START: &str = "reproit.toml has no start command: add start = \"<the command that \
                        starts your server>\" under [app]";

/// Without a sink kind captures stay in `.reproit/captures/`, which a server
/// in a container loses, so the file shows where to set one.
const SINK_EXAMPLE: &str = "# Where captures go. Without kind: .reproit/captures/ on this machine.\n\
                            [sink]\n# kind = \"s3\"   # s3, gcs, azure, or dir\n\
                            # url = \"s3://my-bucket/my-app\"\n\
                            # endpoint = \"http://minio:9000\"   # MinIO and other S3 stores\n\n";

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
        "[app]\n{build}{start}\n{SINK_EXAMPLE}[compare]\nignore = []\n\n[redact]\n\
         fields = {fields}\n"
    )
}

/// The binary that `cargo build` makes: the single `[[bin]]`, or the package
/// when it has `src/main.rs`. `None` when the manifest names no single binary.
fn rust_start(dir: &Path, manifest: &str) -> Result<Option<String>, CliError> {
    let table: toml::Table =
        toml::from_str(manifest).map_err(|e| CliError::Usage(format!("Cargo.toml: {e}")))?;
    let bins = table.get("bin").and_then(toml::Value::as_array);
    let name = match bins.map(Vec::as_slice) {
        Some([bin]) => bin.get("name"),
        None if dir.join("src/main.rs").is_file() => {
            table.get("package").and_then(|p| p.get("name"))
        }
        // Several binaries, or none.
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

/// The start command, the files written, and notes for the user.
type Init = (Option<String>, Vec<String>, Vec<&'static str>);

fn init_rust(dir: &Path, manifest: &str, fields: &[String]) -> Result<Init, CliError> {
    let start = rust_start(dir, manifest)?;
    let config = config_text(Some("cargo build"), start.as_deref(), fields);
    let mut written = Vec::from_iter(write_new(&dir.join(FILE_NAME), &config)?);
    written.extend(write_new(&dir.join("clippy.toml"), &clippy_toml(manifest))?);
    written.extend(write_new(&dir.join("build.rs"), BUILD_RS)?);
    if has_dependency(manifest, "sqlx") {
        let cargo_config = "[env]\n# Build sqlx query macros without a database.\n\
                            SQLX_OFFLINE = \"true\"\n";
        let path = dir.join(".cargo").join("config.toml");
        written.extend(write_new(&path, cargo_config)?);
    }
    Ok((start, written, Vec::new()))
}

/// The rows of a ban table as [path, crate, replacement].
pub(crate) fn bans(table: &str) -> impl Iterator<Item = [&str; 3]> {
    let lines = table.lines();
    lines.filter_map(|line| line.split_whitespace().collect::<Vec<_>>().try_into().ok())
}

/// The ban list, limited to crates the app depends on: clippy rejects a path
/// it cannot resolve.
pub fn clippy_toml(manifest: &str) -> String {
    let entry = |[path, _, replacement]: [&str; 3]| {
        let replacement = replacement.trim_start_matches('~');
        format!(
            "  {{ path = \"{path}\", reason = \"use {replacement}, so Repro It records it\" }},\n"
        )
    };
    let present = |ban: &[&str; 3]| ban[1] == "std" || has_dependency(manifest, ban[1]);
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
    let entry_path = dir.join(&entry);
    let source = read(&entry_path)?;
    let mut updated = source.clone();
    if !source.contains(REGISTER) {
        updated = format!("import \"{REGISTER}\";\n{source}");
    }
    let used = || {
        FRAMEWORKS
            .iter()
            .filter(|f| value["dependencies"].get(f.package).is_some())
    };
    // An app that depends on two frameworks gets the middleware of the one it creates.
    let notes = match used().find_map(|f| with_middleware(&updated, f)) {
        Some(text) => {
            updated = text;
            Vec::new()
        }
        None => used().map(|f| f.note).collect(),
    };
    if updated != source {
        std::fs::write(&entry_path, updated).map_err(|e| CliError::io(&entry, &e))?;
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
    let text = format!("{current}{separator}.reproit/\n");
    std::fs::write(&path, text).map_err(|e| CliError::io(".gitignore", &e))?;
    Ok(vec![".gitignore".into()])
}

/// Adds a new public key under `[sink]` when the config has none, and returns
/// the private key. The result must parse, so a bad edit is never written.
/// The file may still lack a start command, so it is read as plain TOML.
fn add_key(path: &Path) -> Result<Option<String>, CliError> {
    let text = read(path)?;
    let table = |text: &str| -> Result<toml::Table, CliError> {
        toml::from_str(text).map_err(|e| CliError::Config(e.to_string()))
    };
    if table(&text)?
        .get("sink")
        .and_then(|sink| sink.get("public_key"))
        .is_some()
    {
        return Ok(None);
    }
    let (public, private) = generate();
    let mut lines: Vec<String> = text.lines().map(|line| format!("{line}\n")).collect();
    let at = lines.iter().position(|line| line.trim() == "[sink]");
    let at = at.unwrap_or_else(|| {
        lines.push("\n[sink]\n".into());
        lines.len() - 1
    });
    lines.insert(at + 1, format!("public_key = \"{public}\"\n"));
    let text = lines.concat();
    table(&text)?;
    std::fs::write(path, text).map_err(|e| CliError::io(path.display(), &e))?;
    Ok(Some(private))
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
    std::fs::write(path, text).map_err(|e| CliError::io(path.display(), &e))?;
    Ok(Some(path.display().to_string()))
}

fn read(path: &Path) -> Result<String, CliError> {
    std::fs::read_to_string(path).map_err(|e| CliError::io(path.display(), &e))
}

/// A crate in the manifest's dependency tables, by line prefix. The manifest
/// is user input, so this only reads names and never fails.
pub(crate) fn has_dependency(manifest: &str, krate: &str) -> bool {
    let declares =
        |rest: &str| rest.trim_start().starts_with('=') || rest.starts_with(".workspace");
    let mut lines = manifest.lines();
    lines.any(|line| line.trim().strip_prefix(krate).is_some_and(declares))
}

/// The `names` that the manifest depends on.
/// Prisma through its pg adapter goes through the hooked `pg`.
fn dependencies_in(manifest: &str, names: &[String]) -> Vec<String> {
    let adapter = manifest.contains("\"@prisma/adapter-pg\":");
    names
        .iter()
        .filter(|name| has_dependency(manifest, name) || manifest.contains(&format!("\"{name}\":")))
        .filter(|name| !(adapter && *name == "@prisma/client"))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_rules_expire_only_captures_after_the_retention_days() {
        let sink = |text: &str| -> Sink {
            let config = Config::parse(&format!("[app]\nstart = \"x\"\n[sink]\n{text}"), "t");
            config.unwrap().sink.unwrap()
        };
        let (s3, apply) = lifecycle(&sink("kind = \"s3\"\nurl = \"s3://caps/todo\"")).unwrap();
        assert_eq!(s3["Rules"][0]["Filter"]["Prefix"], "todo/captures/");
        assert_eq!(s3["Rules"][0]["Expiration"]["Days"], 30);
        assert!(apply.contains("--bucket caps"));
        let gcs = sink("kind = \"gcs\"\nurl = \"gs://caps\"\nretention_days = 7");
        let (gcs, _) = lifecycle(&gcs).unwrap();
        assert_eq!(
            gcs["rule"][0]["condition"],
            json!({"age": 7, "matchesPrefix": ["captures/"]})
        );
        let (azure, _) =
            lifecycle(&sink("kind = \"azure\"\nurl = \"azure://acct/caps/p\"")).unwrap();
        let filters = &azure["rules"][0]["definition"]["filters"];
        assert_eq!(filters["prefixMatch"], json!(["caps/p/captures/"]));
        assert!(lifecycle(&sink("kind = \"dir\"\nurl = \"caps\"")).is_none());
        // Open triage groups and the subject index expire after the most days.
        assert_eq!(s3["Rules"][1]["Filter"]["Prefix"], "todo/triaged/");
        assert_eq!(s3["Rules"][2]["Expiration"]["Days"], RETENTION_DAYS_MAX);
        let held = json!({"age": RETENTION_DAYS_MAX, "matchesPrefix": ["triaged/", "subjects/"]});
        assert_eq!(gcs["rule"][1]["condition"], held);
        let filters = &azure["rules"][1]["definition"]["filters"];
        assert_eq!(
            filters["prefixMatch"],
            json!(["caps/p/triaged/", "caps/p/subjects/"])
        );
    }

    #[test]
    fn every_ban_has_a_path_a_crate_and_a_replacement() {
        for table in [RUST_BANS, RUST_BANNED_TYPES] {
            assert_eq!(bans(table).count(), table.lines().count());
        }
        assert_eq!(bans(RUST_BANS).count(), 34);
        assert_eq!(bans(RUST_BANNED_TYPES).count(), 17);
    }

    #[test]
    fn clippy_bans_only_present_crates() {
        let manifest = "[dependencies]\ntokio = \"1\"\nuuid = { version = \"1\" }\n";
        let toml = clippy_toml(manifest);
        assert!(toml.contains("tokio::spawn"));
        assert!(toml.contains("uuid::Uuid::new_v4"));
        assert!(toml.contains("std::env::var"));
        assert!(!toml.contains("sqlx::query"));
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
        };
        assert_eq!(run(&args, true).unwrap(), ExitCode::SUCCESS);
        let config = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(
            config.starts_with("[app]\n\n# Where captures go."),
            "{config}"
        );
        let with_start = config.replace("[app]\n", "[app]\nstart = \"node app.js\"\n");
        let sink = Config::parse(&with_start, "t").unwrap().sink.unwrap();
        let public_key = sink.public_key.clone().unwrap();
        assert!(config.contains(&format!("[sink]\npublic_key = \"{public_key}\"\n# kind")));
        assert_eq!(
            sink.location().unwrap(),
            SinkLocation::Dir(".reproit".into())
        );
        assert_eq!(
            config_text(Some("cargo build"), Some("./target/debug/a \"b\""), &[]),
            format!(
                "[app]\nbuild = \"cargo build\"\nstart = './target/debug/a \"b\"'\n\n\
                 {SINK_EXAMPLE}[compare]\nignore = []\n\n[redact]\nfields = []\n"
            )
        );
    }

    #[test]
    fn init_adds_one_key_pair_and_keeps_an_existing_public_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let open = |private: &str| {
            reproit_engine::sink::seal::Opener::parse(Some(private)).unwrap();
        };
        std::fs::write(
            &path,
            "[app]\nstart = \"x\"\n[sink]\nkind = \"dir\"\nurl = \"c\"",
        )
        .unwrap();
        open(&add_key(&path).unwrap().unwrap());
        let config = Config::load(&path).unwrap();
        let sink = config.sink.unwrap();
        assert!(sink.public_key.unwrap().starts_with("age1pq1"));
        assert_eq!(sink.url, "c");
        assert_eq!(add_key(&path).unwrap(), None, "a second run keeps the key");

        std::fs::write(&path, "[app]\nstart = \"x\"\n").unwrap();
        open(&add_key(&path).unwrap().unwrap());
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
            redact_fields(&given).unwrap(),
            ["$.email", "$.password", "$.token", "$.phone"]
        );
        assert!(redact_fields(&["email".to_owned()]).is_err());
    }

    #[test]
    fn unhooked_dependencies_are_found() {
        let compat = coverage::compat();
        let (rust, node) = (&compat.rust.unhooked_io, &compat.node.unhooked_io);
        let manifest = "[dependencies]\ndiesel = \"2\"\naxum = \"0.8\"\n";
        assert_eq!(dependencies_in(manifest, rust), ["diesel"]);
        let package = r#"{"dependencies": {"mongoose": "8", "express": "5"}}"#;
        assert_eq!(dependencies_in(package, node), ["mongoose"]);
        let prisma = r#"{"dependencies": {"@prisma/client": "7"}}"#;
        assert_eq!(dependencies_in(prisma, node), ["@prisma/client"]);
        let adapter = r#"{"dependencies": {"@prisma/client": "7", "@prisma/adapter-pg": "7"}}"#;
        assert_eq!(dependencies_in(adapter, node), [] as [&str; 0]);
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
