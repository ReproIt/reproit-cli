//! `reproit init`: detects the framework and writes `reproit.toml`. For Rust
//! it also writes `clippy.toml` (the ban list that makes the compiler enforce
//! complete capture), `build.rs` (the git revision), and offline `sqlx`
//! builds. For TypeScript it adds the register import. It lists the
//! dependencies it knows the SDK does not hook. For an `s3`, `gcs`, or
//! `azure` sink it prints the bucket lifecycle rule that expires captures.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use reproit_record::config::{Config, FILE_NAME, JsonPath, Sink, SinkLocation};
use serde_json::{Value, json};

use crate::commands::print_json;
use crate::error::CliError;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// A body field rule to redact, for example `$.email`. Repeat it. Without
    /// it, init asks, or uses `$.email`, `$.password`, and `$.token`.
    #[arg(long = "redact")]
    pub redact: Vec<String>,
    /// The project directory.
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,
}

const DEFAULT_FIELDS: [&str; 3] = ["$.email", "$.password", "$.token"];

/// One ban per line: the raw call, the crate that must be a dependency for
/// the path to resolve, and the replacement.
const RUST_BANS: &str = "\
std::time::SystemTime::now std reproit::time::now
std::time::Instant::now std reproit::time::Instant::now
std::env::var std reproit::env::var
std::env::var_os std reproit::env::var
std::thread::sleep std reproit::time::sleep
chrono::Utc::now chrono reproit::time::utc
chrono::Local::now chrono reproit::time::utc
tokio::time::sleep tokio reproit::time::sleep
tokio::time::timeout tokio reproit::time::timeout
tokio::time::interval tokio reproit::time::interval
tokio::time::Instant::now tokio reproit::time::Instant::now
tokio::spawn tokio reproit::spawn
tokio::task::spawn tokio reproit::spawn
uuid::Uuid::new_v4 uuid reproit::uuid::new_v4
rand::random rand reproit::rand::u64
rand::rng rand reproit::rand::fill
rand::thread_rng rand reproit::rand::fill
getrandom::fill getrandom reproit::rand::fill
sqlx::query sqlx reproit::sqlx::query
sqlx::query_as sqlx reproit::sqlx::query
sqlx::raw_sql sqlx reproit::sqlx::raw_sql
sqlx::Pool::connect sqlx reproit::sqlx::PgPool::connect
sqlx::pool::PoolOptions::connect sqlx reproit::sqlx::PgPool::connect_with
redis::Client::open redis reproit::redis::Client::open
redis::cmd redis reproit::redis::cmd
reqwest::Client::execute reqwest reproit::http::Client::execute
reqwest::RequestBuilder::send reqwest reproit::http::RequestBuilder::send
reqwest::get reqwest reproit::http::Client
jsonwebtoken::encode jsonwebtoken reproit::crypto::jwt_encode
jsonwebtoken::decode jsonwebtoken reproit::crypto::jwt_decode
argon2::PasswordHasher::hash_password argon2 reproit::crypto::argon2_hash
argon2::PasswordVerifier::verify_password argon2 reproit::crypto::argon2_verify
axum::serve axum reproit::serve";

/// Banned types, in the same form.
const RUST_BANNED_TYPES: &str = "\
rand::rngs::OsRng rand reproit::rand::fill
rand::rngs::ThreadRng rand reproit::rand::fill";

/// Dependencies that do I/O the SDK does not hook yet.
const UNHOOKED_RUST: &str = "diesel sea-orm mongodb tokio-postgres mysql_async lapin rdkafka \
                             tonic aws-sdk-s3 aws-config hyper ureq surf isahc fred";
const UNHOOKED_NODE: &str = "mongoose kafkajs amqplib @grpc/grpc-js node-fetch axios got \
                             better-sqlite3 sqlite3 @prisma/client nodemailer";

const BUILD_RS: &str = r#"//! Embeds the git revision, so every capture names the build that made it.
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
    let dir = &args.dir;
    let fields = redact_fields(&args.redact)?;
    let (mut written, mut notes) = (Vec::new(), Vec::new());
    let (start, unhooked) = if dir.join("Cargo.toml").is_file() {
        let manifest = read(&dir.join("Cargo.toml"))?;
        let start = rust_start(dir, &manifest)?;
        written.extend(init_rust(dir, &manifest, start.as_deref(), &fields)?);
        (start, dependencies_in(&manifest, UNHOOKED_RUST))
    } else if dir.join("package.json").is_file() {
        let package = read(&dir.join("package.json"))?;
        let (start, files) = init_node(dir, &package, &fields, &mut notes)?;
        written.extend(files);
        (start, dependencies_in(&package, UNHOOKED_NODE))
    } else {
        let reason = format!("{} has no Cargo.toml or package.json", dir.display());
        return Err(CliError::Usage(reason));
    };
    written.extend(ignore_local_store(dir)?);
    // An existing reproit.toml is the user's, with its own start command.
    if start.is_none() && written.iter().any(|path| path.ends_with(FILE_NAME)) {
        notes.push(NO_START);
    }
    let sink = Config::load(&dir.join(FILE_NAME))
        .ok()
        .and_then(|config| config.sink);
    let rule = sink.as_ref().and_then(lifecycle);
    if json {
        let lifecycle = rule.map(|(rule, apply)| json!({ "rule": rule, "apply": apply }));
        print_json(&json!({
            "written": written, "start": start, "notes": notes, "unhooked": unhooked,
            "lifecycle": lifecycle,
        }));
        return Ok(ExitCode::SUCCESS);
    }
    if let Some((rule, apply)) = rule {
        let rule = serde_json::to_string_pretty(&rule).unwrap_or_default();
        println!(
            "Lifecycle rule for the sink bucket. Save it as reproit-lifecycle.json:\n{rule}\n\
             Apply it with: {apply}\nThis replaces the rules the bucket has. Merge them first. \
             The rule does not cover triaged/, so captures of a triaged failure stay."
        );
    }
    for path in &written {
        println!("wrote {path}");
    }
    for note in &notes {
        println!("{note}");
    }
    for name in &unhooked {
        println!(
            "warning: {name} does I/O that Repro It does not record; replay reports it as diverged"
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// The bucket rule that deletes `captures/` objects after the retention
/// days, and the command that applies it. `None` for `dir`, which uses
/// `reproit prune`.
pub fn lifecycle(sink: &Sink) -> Option<(Value, String)> {
    let days = sink.retention_days();
    let under = |prefix: &str| {
        format!("{prefix}/captures/")
            .trim_start_matches('/')
            .to_owned()
    };
    let file = "reproit-lifecycle.json";
    match sink.location().ok()? {
        SinkLocation::S3 { bucket, prefix } => Some((
            json!({ "Rules": [{
                "ID": "reproit-captures", "Status": "Enabled",
                "Filter": { "Prefix": under(&prefix) }, "Expiration": { "Days": days },
            }] }),
            format!(
                "aws s3api put-bucket-lifecycle-configuration --bucket {bucket} \
                 --lifecycle-configuration file://{file}"
            ),
        )),
        SinkLocation::Gcs { bucket, prefix } => Some((
            json!({ "rule": [{
                "action": { "type": "Delete" },
                "condition": { "age": days, "matchesPrefix": [under(&prefix)] },
            }] }),
            format!("gcloud storage buckets update gs://{bucket} --lifecycle-file={file}"),
        )),
        SinkLocation::Azure {
            account,
            container,
            prefix,
        } => Some((
            json!({ "rules": [{
                "enabled": true, "name": "reproit-captures", "type": "Lifecycle",
                "definition": {
                    "actions": { "baseBlob": { "delete": { "daysAfterModificationGreaterThan": days } } },
                    "filters": {
                        "blobTypes": ["blockBlob"],
                        "prefixMatch": [format!("{container}/{}", under(&prefix))],
                    },
                },
            }] }),
            format!(
                "az storage account management-policy create --account-name {account} \
                 --resource-group <group> --policy @{file}"
            ),
        )),
        SinkLocation::Dir(_) | SinkLocation::Cloud => None,
    }
}

fn redact_fields(given: &[String]) -> Result<Vec<String>, CliError> {
    let mut fields = given.to_vec();
    if fields.is_empty() && std::io::stdin().is_terminal() {
        print!("Body fields to redact [{}]: ", DEFAULT_FIELDS.join(", "));
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
        let parts = line.split([',', ' ']);
        fields = parts.filter(|f| !f.is_empty()).map(str::to_owned).collect();
    }
    if fields.is_empty() {
        fields = DEFAULT_FIELDS.map(str::to_owned).to_vec();
    }
    for field in &fields {
        JsonPath::try_from(field.clone()).map_err(CliError::Usage)?;
    }
    Ok(fields)
}

const NO_START: &str = "reproit.toml has no start command: add start = \"<the command that \
                        starts your server>\" under [app]";

/// `reproit.toml`. Without a start command it has no `start` line, so the
/// user adds the right one instead of finding a wrong guess later.
fn config_text(build: Option<&str>, start: Option<&str>, fields: &[String]) -> String {
    let build = build
        .map(|b| format!("build = \"{b}\"\n"))
        .unwrap_or_default();
    let start = start
        .map(|s| format!("start = {}\n", toml::Value::from(s)))
        .unwrap_or_default();
    format!(
        "[app]\n{build}{start}port = 8080\n\n[compare]\nignore = []\n\n[redact]\nfields = {}\n",
        toml_list(fields)
    )
}

/// The binary that `cargo build` makes: the single `[[bin]]`, or the package
/// when it has `src/main.rs`. `None` when the manifest names no single binary.
fn rust_start(dir: &Path, manifest: &str) -> Result<Option<String>, CliError> {
    let table: toml::Table =
        toml::from_str(manifest).map_err(|e| CliError::Usage(format!("Cargo.toml: {e}")))?;
    let name = match table
        .get("bin")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
    {
        Some([bin]) => bin.get("name"),
        None if dir.join("src").join("main.rs").is_file() => {
            table.get("package").and_then(|package| package.get("name"))
        }
        // Several binaries, or none.
        _ => None,
    };
    Ok(name
        .and_then(toml::Value::as_str)
        .map(|name| format!("./target/debug/{name}")))
}

/// `scripts.start`, then `node <main>`.
fn node_start(package: &Value) -> Option<String> {
    let script = package["scripts"]["start"].as_str().map(str::trim);
    let script = script
        .filter(|script| !script.is_empty())
        .map(str::to_owned);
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
    candidates
        .find(|file| dir.join(file).is_file())
        .map(str::to_owned)
}

fn init_rust(
    dir: &Path,
    manifest: &str,
    start: Option<&str>,
    fields: &[String],
) -> Result<Vec<String>, CliError> {
    let config = config_text(Some("cargo build"), start, fields);
    let mut written = Vec::new();
    written.extend(write_new(&dir.join(FILE_NAME), &config)?);
    written.extend(write_new(&dir.join("clippy.toml"), &clippy_toml(manifest))?);
    written.extend(write_new(&dir.join("build.rs"), BUILD_RS)?);
    if has_dependency(manifest, "sqlx") {
        let cargo_config =
            "[env]\n# Build sqlx query macros without a database.\nSQLX_OFFLINE = \"true\"\n";
        written.extend(write_new(
            &dir.join(".cargo").join("config.toml"),
            cargo_config,
        )?);
    }
    Ok(written)
}

/// The rows of a ban table as [path, crate, replacement].
fn bans(table: &str) -> impl Iterator<Item = [&str; 3]> {
    table
        .lines()
        .filter_map(|line| line.split_whitespace().collect::<Vec<_>>().try_into().ok())
}

/// The ban list, limited to crates the app depends on: clippy rejects a path
/// it cannot resolve.
pub fn clippy_toml(manifest: &str) -> String {
    let entry = |[path, _, replacement]: [&str; 3]| {
        format!(
            "  {{ path = \"{path}\", reason = \"use {replacement}, so Repro It records it\" }},\n"
        )
    };
    let present = |ban: &[&str; 3]| ban[1] == "std" || has_dependency(manifest, ban[1]);
    let entries = |table| {
        bans(table)
            .filter(present)
            .map(entry)
            .collect::<Vec<_>>()
            .concat()
    };
    let (methods, types) = (entries(RUST_BANS), entries(RUST_BANNED_TYPES));
    format!(
        "# Written by `reproit init`. Every call from outside the process must go\n\
         # through a Repro It hook, so capture is complete.\n\
         disallowed-methods = [\n{methods}]\ndisallowed-types = [\n{types}]\n"
    )
}

/// The start command and the files written.
type NodeInit = (Option<String>, Vec<String>);

fn init_node(
    dir: &Path,
    package: &str,
    fields: &[String],
    notes: &mut Vec<&str>,
) -> Result<NodeInit, CliError> {
    let value: Value =
        serde_json::from_str(package).map_err(|e| CliError::Usage(format!("package.json: {e}")))?;
    let start = node_start(&value);
    let mut written = Vec::new();
    written.extend(write_new(
        &dir.join(FILE_NAME),
        &config_text(None, start.as_deref(), fields),
    )?);
    let Some(entry) = node_entry(dir, &value, start.as_deref()) else {
        notes.push("add import \"@reproit/sdk/register\" as the first line of your entry file");
        return Ok((start, written));
    };
    let entry_path = dir.join(&entry);
    let source = read(&entry_path)?;
    if !source.contains("@reproit/sdk/register") {
        let updated = format!("import \"@reproit/sdk/register\";\n{source}");
        std::fs::write(&entry_path, updated).map_err(|e| CliError::io(&entry, &e))?;
        written.push(entry);
    }
    Ok((start, written))
}

fn ignore_local_store(dir: &Path) -> Result<Vec<String>, CliError> {
    let path = dir.join(".gitignore");
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    if current.lines().any(|line| line.trim() == ".reproit/") {
        return Ok(Vec::new());
    }
    let separator = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    std::fs::write(&path, format!("{current}{separator}.reproit/\n"))
        .map_err(|e| CliError::io(".gitignore", &e))?;
    Ok(vec![".gitignore".into()])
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

fn toml_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("\"{item}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

/// A crate in the manifest's dependency tables, by line prefix. The manifest
/// is user input, so this only reads names and never fails.
fn has_dependency(manifest: &str, krate: &str) -> bool {
    manifest.lines().any(|line| {
        line.trim().strip_prefix(krate).is_some_and(|rest| {
            rest.trim_start().starts_with('=') || rest.starts_with(".workspace")
        })
    })
}

/// The names in the space-separated `names` that the manifest depends on.
fn dependencies_in(manifest: &str, names: &str) -> Vec<String> {
    names
        .split_whitespace()
        .filter(|name| has_dependency(manifest, name) || manifest.contains(&format!("\"{name}\":")))
        .map(str::to_owned)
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
    }

    #[test]
    fn every_ban_has_a_path_a_crate_and_a_replacement() {
        for table in [RUST_BANS, RUST_BANNED_TYPES] {
            assert_eq!(bans(table).count(), table.lines().count());
        }
        assert_eq!(bans(RUST_BANS).count(), 33);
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
        };
        assert_eq!(run(&args, true).unwrap(), ExitCode::SUCCESS);
        let config = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(config.starts_with("[app]\nport = 8080\n"), "{config}");
        let with_start = config.replace("[app]\n", "[app]\nstart = \"node app.js\"\n");
        assert!(Config::parse(&with_start, "t").is_ok());
        assert_eq!(
            config_text(Some("cargo build"), Some("./target/debug/a \"b\""), &[]),
            "[app]\nbuild = \"cargo build\"\nstart = './target/debug/a \"b\"'\nport = 8080\n\n\
             [compare]\nignore = []\n\n[redact]\nfields = []\n"
        );
    }

    #[test]
    fn unhooked_dependencies_are_found() {
        let manifest = "[dependencies]\ndiesel = \"2\"\naxum = \"0.8\"\n";
        assert_eq!(dependencies_in(manifest, UNHOOKED_RUST), ["diesel"]);
        let package = r#"{"dependencies": {"mongoose": "8", "express": "5"}}"#;
        assert_eq!(dependencies_in(package, UNHOOKED_NODE), ["mongoose"]);
    }
}
