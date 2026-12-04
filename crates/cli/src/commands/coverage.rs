//! `reproit init --check`: classifies each direct dependency in the lockfile
//! against `compat.json`, the versions CI tests, and tests the sink. It fails
//! on a dependency that does I/O no hook records, and on a failed sink step.
//! It warns on file reads in app code, which no hook records either. For an
//! `s3`, `gcs`, or `azure` sink it prints the bucket lifecycle rule. `init`
//! runs the same checks.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use reproit_engine::sink::seal::{Opener, PRIVATE_KEY, PUBLIC_KEY, Seal};
use reproit_engine::sink::{SinkError, Store};
use reproit_record::config::FILE_NAME;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{file_reads, init, print, retention};
use crate::error::CliError;

const COMPAT: &str = include_str!("../../../../compat.json");
/// The lockfile of a large app is a few MiB.
const MAX_FILE_BYTES: u64 = 64 << 20;
const LOCKFILES: &str = "Cargo.lock package-lock.json pnpm-lock.yaml yarn.lock bun.lock";
const UNHOOKED: &str = "does I/O that Repro It does not record";
const NPM_ONLY: &str = "is not supported: init --check reads package-lock.json from npm";

#[derive(Deserialize)]
struct Compat {
    rust: Sdk,
    node: Sdk,
}

#[derive(Deserialize)]
struct Sdk {
    hooked: BTreeMap<String, Tested>,
    unhooked_io: Vec<String>,
}

#[derive(Deserialize)]
struct Tested {
    oldest: String,
    newest: String,
    /// The unhooked library this one makes hooked, as the pg adapter does
    /// for `@prisma/client`.
    covers: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Hooked,
    OutOfRange,
    Unhooked,
    Other,
}

#[derive(Debug, Serialize)]
struct Dependency {
    name: String,
    version: String,
    status: Status,
    /// The tested versions of a hooked library.
    tested: Option<String>,
}

/// Direct dependencies as (name, version), and the lockfile they come from.
type Found = Result<(PathBuf, Vec<(String, String)>), CliError>;
type Steps = Vec<(&'static str, Result<(), String>)>;

fn compat() -> Compat {
    serde_json::from_str(COMPAT).expect("compat.json is valid, a test checks it")
}

pub fn run(dir: &Path, json: bool) -> Result<ExitCode, CliError> {
    let (mut report, failed) = check(dir, json)?;
    let sink = init::sink_of(&dir.join(FILE_NAME)).ok().flatten();
    let rule = sink.and_then(|sink| retention::lifecycle(&sink));
    let lifecycle = rule
        .as_ref()
        .map(|(rule, apply)| json!({ "rule": rule, "apply": apply }));
    report["lifecycle"] = lifecycle.unwrap_or_default();
    let _ = print(json, &report, |_| {
        if let Some((rule, apply)) = &rule {
            retention::print_lifecycle(rule, apply);
        }
    });
    Ok(ExitCode::from(u8::from(failed)))
}

/// Runs the checks: the report, and true when one failed. In text mode it
/// prints the result at once.
pub fn check(dir: &Path, json: bool) -> Result<(Value, bool), CliError> {
    let dir = std::fs::canonicalize(dir).map_err(|e| CliError::io(dir.display(), &e))?;
    let (sdk, (lockfile, mut found)) = if dir.join("Cargo.toml").is_file() {
        (compat().rust, cargo_dependencies(&dir)?)
    } else if dir.join("package.json").is_file() {
        (compat().node, npm_dependencies(&dir)?)
    } else {
        let reason = format!("{} has no Cargo.toml or package.json", dir.display());
        return Err(CliError::Usage(reason));
    };
    found.sort();
    let dependencies = classify(&sdk, found);
    let (store, steps) = test_sink(&dir);
    // A file read is a warning, not a failure: a file that the app ships
    // reads the same in replay.
    let file_reads = file_reads::scan(&dir);
    let failed = dependencies.iter().any(|d| d.status == Status::Unhooked)
        || steps.iter().any(|(_, result)| result.is_err());
    let step = |(step, result): (_, Result<_, _>)| json!({ "step": step, "error": result.err() });
    let steps: Vec<_> = steps.into_iter().map(step).collect();
    if !json {
        text(&lockfile, &dependencies, &store, &steps);
        file_reads_text(&file_reads);
    }
    let report = json!({ "lockfile": lockfile, "dependencies": dependencies,
        "sink": store, "steps": steps, "file_reads": file_reads, "ok": !failed });
    Ok((report, failed))
}

fn file_reads_text(scan: &file_reads::Scan) {
    if scan.reads.is_empty() {
        return;
    }
    println!("File reads:");
    for read in &scan.reads {
        let (file, line, call) = (&read.file, read.line, &read.call);
        println!("  warning: {file}:{line}: {call} reads a file");
    }
    if scan.more > 0 {
        println!("  warning: {} more file reads", scan.more);
    }
    for line in file_reads::ADVICE {
        println!("  {line}");
    }
}

fn text(lockfile: &Path, dependencies: &[Dependency], store: &str, steps: &[Value]) {
    println!("Dependencies in {}:", lockfile.display());
    let mut others = Vec::new();
    for dependency in dependencies {
        let (name, version) = (&dependency.name, &dependency.version);
        let tested = dependency.tested.as_deref().unwrap_or_default();
        match dependency.status {
            Status::Hooked => println!("  hooked        {name} {version}"),
            Status::OutOfRange => println!("  out of range  {name} {version}: CI tests {tested}"),
            Status::Unhooked => println!("  not hooked    {name} {version}: {UNHOOKED}"),
            Status::Other => others.push(name.as_str()),
        }
    }
    let others = others.join(", ");
    if !others.is_empty() {
        println!("  other         {others}: not on the hooked or the unhooked I/O list");
    }
    println!("Sink test, {store}:");
    for step in steps {
        let error = step["error"].as_str().map(|e| format!("failed: {e}"));
        let name = step["step"].as_str().unwrap_or_default();
        println!("  {name:<6}  {}", error.as_deref().unwrap_or("ok"));
    }
    if std::env::var_os(PRIVATE_KEY).is_none() {
        println!("  unseal  not tested: {PRIVATE_KEY} is not set");
    }
}

/// Each direct dependency with its status. A hooked library's version is in
/// range from the oldest tested version up to the next breaking version
/// after the newest, because the semver rules make those compatible.
fn classify(sdk: &Sdk, found: Vec<(String, String)>) -> Vec<Dependency> {
    let covers = |(name, _): &(String, String)| sdk.hooked.get(name)?.covers.clone();
    let covered: Vec<String> = found.iter().filter_map(covers).collect();
    // The SDK itself is neither a hooked library nor an unknown one.
    let found = found
        .into_iter()
        .filter(|(name, _)| !matches!(name.as_str(), "@reproit/sdk" | "reproit"));
    let dependency = |(name, version): (String, String)| {
        let hooked = sdk.hooked.get(&name);
        let status = match hooked {
            Some(tested) if in_range(&version, tested) => Status::Hooked,
            Some(_) => Status::OutOfRange,
            None if sdk.unhooked_io.contains(&name) && !covered.contains(&name) => Status::Unhooked,
            None => Status::Other,
        };
        let tested = hooked.map(|t| format!("{} to {}", t.oldest, t.newest));
        Dependency {
            name,
            version,
            status,
            tested,
        }
    };
    found.into_iter().map(dependency).collect()
}

fn in_range(version: &str, tested: &Tested) -> bool {
    let parse = |text: &str| -> Option<[u64; 3]> {
        let core = text.split(['-', '+']).next()?;
        let parts = core.split('.').map(|part| part.parse().ok());
        parts.collect::<Option<Vec<u64>>>()?.try_into().ok()
    };
    // The compatible line starts at the first component that is not zero.
    let line = |v: [u64; 3]| match v {
        [0, 0, patch] => [0, 0, patch],
        [0, minor, _] => [0, minor, 0],
        [major, ..] => [major, 0, 0],
    };
    match (parse(version), parse(&tested.oldest), parse(&tested.newest)) {
        (Some(v), Some(oldest), Some(newest)) => oldest <= v && line(v) <= line(newest),
        _ => false,
    }
}

/// Runs the four sink steps against `[sink]`, or the local store when there
/// is none. A sink that cannot open is one failed step.
fn test_sink(dir: &Path) -> (String, Steps) {
    let open_failed = |error: String| vec![("open", Err(error))];
    // Only `[sink]` counts here, so a file with no start command yet passes.
    let sink = match init::sink_of(&dir.join(FILE_NAME)) {
        Ok(sink) => sink,
        Err(error) => return (FILE_NAME.into(), open_failed(error)),
    };
    let sink = sink.as_ref();
    let name = sink.map_or_else(|| ".reproit/ (no [sink])".into(), |sink| sink.url.clone());
    let store = match Store::open(sink, dir) {
        Ok(store) => store,
        Err(error) => return (name, open_failed(error.to_string())),
    };
    let text = |(step, r): (_, Result<_, SinkError>)| (step, r.map_err(|e| e.to_string()));
    let mut steps: Steps = store.check().into_iter().map(text).collect();
    let public_key = sink.and_then(|sink| sink.public_key.as_deref());
    let sealed = public_key
        .ok_or_else(|| SinkError::Seal(format!("{PUBLIC_KEY} is not set: run `reproit init`")));
    let sealed = sealed.and_then(|key| sealed_round_trip(&store, &Seal::parse(key)?));
    let opened = sealed
        .as_ref()
        .ok()
        .filter(|_| std::env::var_os(PRIVATE_KEY).is_some());
    let differs = || SinkError::Check("the opened object is different".into());
    let opened = opened.map(|sealed| {
        let plain = Opener::from_env()?.open(sealed)?;
        (plain == SEALED_BODY).then_some(()).ok_or_else(differs)
    });
    steps.push(("seal", sealed.map(drop).map_err(|e| e.to_string())));
    steps.extend(opened.map(|opened| ("unseal", opened.map_err(|e| e.to_string()))));
    (name, steps)
}

const SEALED_BODY: &[u8] = b"{\"check\":\"sealed\"}";

/// Writes a sealed test object, reads it back, and deletes it.
fn sealed_round_trip(store: &Store, seal: &Seal) -> Result<Vec<u8>, SinkError> {
    let key = format!("check/sealed-{}.json", std::process::id());
    store.put(&key, &seal.seal(SEALED_BODY)?)?;
    let read = store.get(&key)?;
    store.delete(&key)?;
    read.ok_or_else(|| SinkError::Check("the sealed object written is not found".into()))
}

/// The nearest lockfile at or above `dir`.
fn lockfile(dir: &Path) -> Option<PathBuf> {
    let lockfiles = |up: &Path| LOCKFILES.split(' ').map(|name| up.join(name)).collect();
    let all: Vec<Vec<PathBuf>> = dir.ancestors().map(lockfiles).collect();
    all.into_iter().flatten().find(|path| path.is_file())
}

fn field<'a>(value: &'a toml::Value, key: &str) -> &'a str {
    let text = value.get(key).and_then(toml::Value::as_str);
    text.unwrap_or_default()
}

/// The direct `[dependencies]` of the package in `dir`, with their versions
/// in `Cargo.lock`. Path dependencies are the app's own code.
fn cargo_dependencies(dir: &Path) -> Found {
    let parse = |path: &Path| -> Result<toml::Value, CliError> {
        let text = read(path, MAX_FILE_BYTES)?;
        toml::from_str(&text).map_err(|e| CliError::Usage(format!("{}: {e}", path.display())))
    };
    let manifest = parse(&dir.join("Cargo.toml"))?;
    let package = manifest.get("package").map(|p| field(p, "name"));
    let no_package = || CliError::Usage("Cargo.toml has no [package]: run in its member".into());
    let package = package.ok_or_else(no_package)?;
    let targets = manifest
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter();
    let tables = targets.flat_map(|t| t.values().filter_map(|t| t.get("dependencies")));
    let tables = manifest.get("dependencies").into_iter().chain(tables);
    let entries = tables.filter_map(toml::Value::as_table).flatten();
    let names = entries.map(|(key, v)| v.get("package").and_then(|p| p.as_str()).unwrap_or(key));
    let lock_path = lockfile(dir).filter(|path| path.ends_with("Cargo.lock"));
    let no_lock = || CliError::Usage("no Cargo.lock: run cargo generate-lockfile".into());
    let lock_path = lock_path.ok_or_else(no_lock)?;
    let lock = parse(&lock_path)?;
    let packages = lock.get("package").and_then(toml::Value::as_array);
    let packages = packages.map(Vec::as_slice).unwrap_or_default();
    // A local package has no source.
    let local = |p: &toml::Value| p.get("source").is_none();
    let is_root = |p: &&toml::Value| local(p) && field(p, "name") == package;
    let root = packages.iter().find(is_root);
    let no_root = || CliError::Usage(format!("{package} is not in Cargo.lock: run cargo build"));
    let listed = root.ok_or_else(no_root)?.get("dependencies");
    // An entry is "name", or "name version" when the lock holds several.
    let listed = listed.and_then(toml::Value::as_array).map(Vec::as_slice);
    let listed = listed.unwrap_or_default();
    let mut found = Vec::new();
    for name in names {
        let entry = listed.iter().filter_map(toml::Value::as_str);
        let Some(entry) = entry.clone().find(|d| d.split(' ').next() == Some(name)) else {
            continue; // An optional dependency that no feature enables.
        };
        let version = entry.split(' ').nth(1);
        let same = |p: &&toml::Value| {
            field(p, "name") == name && version.is_none_or(|v| field(p, "version") == v)
        };
        if let Some(p) = packages.iter().find(same).filter(|p| !local(p)) {
            found.push((name.to_owned(), field(p, "version").to_owned()));
        }
    }
    Ok((lock_path, found))
}

/// The `dependencies` and `optionalDependencies` of `package.json`, with
/// their versions in `package-lock.json`. Linked packages are the app's own.
fn npm_dependencies(dir: &Path) -> Found {
    let parse = |path: &Path| -> Result<Value, CliError> {
        let text = read(path, MAX_FILE_BYTES)?;
        let invalid = |e| CliError::Usage(format!("{}: {e}", path.display()));
        serde_json::from_str(&text).map_err(invalid)
    };
    let package = parse(&dir.join("package.json"))?;
    let lock_path = lockfile(dir).filter(|path| !path.ends_with("Cargo.lock"));
    let no_lock = || CliError::Usage("no package-lock.json: run npm install".into());
    let lock_path = lock_path.ok_or_else(no_lock)?;
    if !lock_path.ends_with("package-lock.json") {
        let reason = format!("{} {NPM_ONLY}", lock_path.display());
        return Err(CliError::Usage(reason));
    }
    let lock = parse(&lock_path)?;
    let version = &lock["lockfileVersion"];
    if !matches!(version.as_u64(), Some(2 | 3)) {
        let reason = format!("package-lock.json version {version} {NPM_ONLY}, version 2 or 3");
        return Err(CliError::Usage(reason));
    }
    // An npm workspace member has its own copies under its path in the lock.
    let root = lock_path.parent().unwrap_or(dir);
    let under = dir.strip_prefix(root).unwrap_or(Path::new(""));
    let under = under.join("node_modules");
    let sections = ["dependencies", "optionalDependencies"].map(|key| package[key].as_object());
    let mut found = Vec::new();
    let names = sections
        .into_iter()
        .flatten()
        .flat_map(|section| section.keys());
    for name in names {
        let member = under.join(name).to_string_lossy().replace('\\', "/");
        let keys = [member, format!("node_modules/{name}")];
        let entry = keys.iter().find_map(|key| lock["packages"].get(key));
        let missing = format!("{name} is not in package-lock.json: run npm install");
        let entry = entry.ok_or(CliError::Usage(missing))?;
        let version = entry["version"].as_str().unwrap_or_default();
        if entry["link"] != true {
            found.push((name.clone(), version.to_owned()));
        }
    }
    Ok((lock_path, found))
}

fn read(path: &Path, limit: u64) -> Result<String, CliError> {
    let file = std::fs::File::open(path).map_err(|e| CliError::io(path.display(), &e))?;
    let mut text = String::new();
    let result = file.take(limit + 1).read_to_string(&mut text);
    result.map_err(|e| CliError::io(path.display(), &e))?;
    if text.len() as u64 > limit {
        let reason = format!("{} is larger than {} MiB", path.display(), limit >> 20);
        return Err(CliError::Usage(reason));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tested(oldest: &str, newest: &str) -> Tested {
        let (oldest, newest) = (oldest.into(), newest.into());
        Tested {
            oldest,
            newest,
            covers: None,
        }
    }

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
    }

    #[test]
    fn compat_json_is_valid_and_names_real_tests() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let value: Value = serde_json::from_str(COMPAT).unwrap();
        for (sdk, tests) in [("rust", "crates/sdk/tests"), ("node", "sdk-ts")] {
            for (name, entry) in value[sdk]["hooked"].as_object().unwrap() {
                let entry: Tested = serde_json::from_value(entry.clone()).unwrap();
                assert!(in_range(&entry.oldest, &entry), "{sdk} {name}: oldest");
                assert!(in_range(&entry.newest, &entry), "{sdk} {name}: newest");
                let test = value[sdk]["hooked"][name]["test"].as_str().unwrap();
                let file = if sdk == "rust" {
                    format!("{test}.rs")
                } else {
                    test.to_owned()
                };
                assert!(
                    repo.join(tests).join(&file).is_file(),
                    "{sdk} {name}: no test {file}"
                );
                assert!(
                    value[sdk]["hooked"][name]["io"].is_boolean(),
                    "{sdk} {name}: io"
                );
            }
        }
        let compat = compat();
        for sdk in [&compat.rust, &compat.node] {
            assert!(
                sdk.unhooked_io
                    .iter()
                    .all(|name| !sdk.hooked.contains_key(name))
            );
        }
    }

    #[test]
    fn a_version_is_in_range_from_the_oldest_to_the_next_breaking_version() {
        let pg = tested("8.4.0", "8.23.1");
        let cases = [
            ("8.4.0", true),
            ("8.3.9", false),
            ("8.99.0", true),
            ("9.0.0", false),
        ];
        let cases = cases
            .into_iter()
            .chain([("7.18.2", false), ("8.5.0-rc.1", true)]);
        let cases = cases.chain([("latest", false), ("8.5", false)]);
        for (version, want) in cases {
            assert_eq!(in_range(version, &pg), want, "{version}");
        }
        let argon2 = tested("0.44.0", "0.45.2");
        assert!(in_range("0.45.9", &argon2));
        assert!(!in_range("0.46.0", &argon2));
        assert!(!in_range("0.43.1", &argon2));
        let tiny = tested("0.0.3", "0.0.3");
        assert!(in_range("0.0.3", &tiny) && !in_range("0.0.4", &tiny));
    }

    #[test]
    fn dependencies_are_hooked_out_of_range_unhooked_or_other() {
        use Status::{Hooked, Other, OutOfRange, Unhooked};
        let compat = compat();
        let found = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(n, v)| ((*n).into(), (*v).into()))
                .collect()
        };
        let node = [
            ("pg", "8.23.1"),
            ("redis", "3.1.2"),
            ("mongoose", "8.0.0"),
            ("ms", "2.1.3"),
            ("@reproit/sdk", "0.1.0"),
        ];
        let statuses: Vec<_> = classify(&compat.node, found(&node))
            .iter()
            .map(|d| d.status)
            .collect();
        assert_eq!(statuses, [Hooked, OutOfRange, Unhooked, Other]);
        // The pg adapter makes Prisma's client hooked.
        let prisma = [("@prisma/client", "7.0.0")];
        assert_eq!(classify(&compat.node, found(&prisma))[0].status, Unhooked);
        let adapter = [("@prisma/client", "7.0.0"), ("@prisma/adapter-pg", "7.0.0")];
        assert_eq!(classify(&compat.node, found(&adapter))[0].status, Other);
        let rust = [("sqlx", "0.7.4"), ("diesel", "2.2.0"), ("serde", "1.0.0")];
        let statuses: Vec<_> = classify(&compat.rust, found(&rust))
            .iter()
            .map(|d| d.status)
            .collect();
        assert_eq!(statuses, [OutOfRange, Unhooked, Other]);
    }

    #[test]
    fn cargo_versions_come_from_the_lock_entry_of_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        write(
            &app,
            "Cargo.toml",
            "[package]\nname = \"app\"\n[dependencies]\nsqlx = \"0.7\"\n\
            db = { package = \"redis\", version = \"0.27\" }\nown = { path = \"../own\" }\n\
            opt = { version = \"1\", optional = true }\n\
            [target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n[dev-dependencies]\ntempfile = \"3\"\n",
        );
        let registry = "source = \"registry+https://github.com/rust-lang/crates.io-index\"";
        let lock = format!(
            "version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = \
             [\"libc\", \"own\", \"redis\", \"sqlx 0.7.4\", \"tempfile\"]\n\
             [[package]]\nname = \"own\"\nversion = \"0.1.0\"\n\
             [[package]]\nname = \"sqlx\"\nversion = \"0.8.6\"\n{registry}\n\
             [[package]]\nname = \"sqlx\"\nversion = \"0.7.4\"\n{registry}\n\
             [[package]]\nname = \"redis\"\nversion = \"0.27.6\"\n{registry}\n\
             [[package]]\nname = \"libc\"\nversion = \"0.2.170\"\n{registry}\n"
        );
        // The lock of a workspace is above the member.
        write(dir.path(), "Cargo.lock", &lock);
        let (path, found) = cargo_dependencies(&app).unwrap();
        assert!(path.ends_with("Cargo.lock"));
        let found: Vec<_> = found.iter().map(|(n, v)| format!("{n} {v}")).collect();
        assert_eq!(found, ["redis 0.27.6", "sqlx 0.7.4", "libc 0.2.170"]);
        write(&app, "Cargo.toml", "[workspace]\nmembers = [\"a\"]\n");
        assert!(cargo_dependencies(&app).is_err());
    }

    #[test]
    fn npm_versions_come_from_package_lock_and_other_lockfiles_fail() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("packages/api");
        let package = r#"{"dependencies": {"pg": "^8", "@reproit/sdk": "file:../sdk", "ms": "2"},
            "optionalDependencies": {"redis": "5"}, "devDependencies": {"axios": "1"}}"#;
        write(&app, "package.json", package);
        let lock = r#"{"lockfileVersion": 3, "packages": {
            "packages/api/node_modules/pg": {"version": "7.18.2"},
            "node_modules/pg": {"version": "8.23.1"},
            "node_modules/@reproit/sdk": {"resolved": "../sdk", "link": true},
            "node_modules/ms": {"version": "2.1.3"},
            "node_modules/redis": {"version": "5.12.4"}}}"#;
        write(dir.path(), "package-lock.json", lock);
        let (_, found) = npm_dependencies(&app).unwrap();
        let found: Vec<_> = found.iter().map(|(n, v)| format!("{n} {v}")).collect();
        // The workspace copy of pg wins over the hoisted one.
        assert_eq!(found, ["ms 2.1.3", "pg 7.18.2", "redis 5.12.4"]);
        write(dir.path(), "package-lock.json", r#"{"lockfileVersion": 1}"#);
        let error = npm_dependencies(&app).unwrap_err().to_string();
        assert!(error.contains("version 1 is not supported"), "{error}");
        write(&app, "pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        let error = npm_dependencies(&app).unwrap_err().to_string();
        assert!(error.contains("pnpm-lock.yaml is not supported"), "{error}");
        std::fs::remove_file(app.join("pnpm-lock.yaml")).unwrap();
        write(
            dir.path(),
            "package-lock.json",
            r#"{"lockfileVersion": 3, "packages": {}}"#,
        );
        let error = npm_dependencies(&app).unwrap_err().to_string();
        assert!(error.contains("is not in package-lock.json"), "{error}");
    }

    #[test]
    fn files_larger_than_the_limit_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Cargo.lock");
        std::fs::write(&path, vec![b'#'; 2 << 20]).unwrap();
        assert!(read(&path, 2 << 20).is_ok());
        let error = read(&path, (2 << 20) - 1).unwrap_err().to_string();
        assert!(error.contains("is larger than"), "{error}");
    }

    #[test]
    fn the_check_fails_on_an_unhooked_dependency_and_on_a_failed_sink_step() {
        let dir = tempfile::tempdir().unwrap();
        let package = r#"{"dependencies": {"pg": "^8"}}"#;
        write(dir.path(), "package.json", package);
        let lock = r#"{"lockfileVersion": 3, "packages": {
            "node_modules/pg": {"version": "8.23.1"}, "node_modules/mongoose": {"version": "8.0.0"}}}"#;
        write(dir.path(), "package-lock.json", lock);
        // Without a public key the SDK writes nothing, so the check fails.
        assert_eq!(run(dir.path(), true).unwrap(), ExitCode::from(1));
        let (_, steps) = test_sink(dir.path());
        let seal = steps.iter().find(|(step, _)| *step == "seal").unwrap();
        assert_eq!(
            seal.1.as_ref().unwrap_err(),
            "[sink] public_key is not set: run `reproit init`"
        );
        let public_key = reproit_engine::sink::seal::generate().0;
        let config = format!("[app]\nstart = \"x\"\n[sink]\npublic_key = \"{public_key}\"\n");
        write(dir.path(), FILE_NAME, &config);
        let (_, steps) = test_sink(dir.path());
        assert_eq!(
            steps.iter().map(|(step, _)| *step).collect::<Vec<_>>()[4],
            "seal"
        );
        assert!(steps.iter().all(|(_, result)| result.is_ok()), "{steps:?}");
        assert!(
            dir.path()
                .join(".reproit/check")
                .read_dir()
                .unwrap()
                .next()
                .is_none()
        );
        assert_eq!(run(dir.path(), true).unwrap(), ExitCode::SUCCESS);
        // A file read is a warning, so the check still passes.
        let server = "const key = readFileSync('/run/secrets/merchant_key');\n";
        write(dir.path(), "server.js", server);
        assert_eq!(file_reads::scan(dir.path()).reads.len(), 1);
        assert_eq!(run(dir.path(), false).unwrap(), ExitCode::SUCCESS);
        write(
            dir.path(),
            "package.json",
            r#"{"dependencies": {"pg": "8", "mongoose": "8"}}"#,
        );
        assert_eq!(run(dir.path(), true).unwrap(), ExitCode::from(1));
        write(dir.path(), "package.json", package);
        // A dir sink under a file cannot be written.
        write(dir.path(), "file", "");
        let config =
            "[app]\nstart = \"node app.js\"\n[sink]\nkind = \"dir\"\nurl = \"file/sink\"\n";
        write(dir.path(), FILE_NAME, config);
        assert_eq!(run(dir.path(), true).unwrap(), ExitCode::from(1));
        let (_, steps) = test_sink(dir.path());
        assert!(steps[0].1.is_err(), "{steps:?}");
    }
}

/// The README table of supported libraries is generated from `compat.json`.
/// `COMPAT_README=1 cargo test -p reproit-cli readme_table` writes it.
#[cfg(test)]
mod readme {
    use std::path::Path;

    use serde_json::Value;

    const START: &str = "<!-- compat-table:start -->\n";
    const END: &str = "<!-- compat-table:end -->";

    fn table() -> String {
        let compat: Value = serde_json::from_str(super::COMPAT).unwrap();
        let mut rows = String::from("| SDK | Library | Oldest tested | Newest tested |\n");
        rows.push_str("|---|---|---|---|\n");
        for (sdk, title) in [("node", "Node.js"), ("rust", "Rust")] {
            for (name, entry) in compat[sdk]["hooked"].as_object().unwrap() {
                let via = entry["via"]
                    .as_str()
                    .map(|via| format!(" (through `{via}`)"));
                let (oldest, newest) = (&entry["oldest"], &entry["newest"]);
                let (oldest, newest) = (oldest.as_str().unwrap(), newest.as_str().unwrap());
                let via = via.unwrap_or_default();
                let row = format!("| {title} | `{name}`{via} | {oldest} | {newest} |\n");
                rows.push_str(&row);
            }
        }
        rows
    }

    #[test]
    fn readme_table_matches_compat_json() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
        let readme = std::fs::read_to_string(&path).unwrap();
        let (before, rest) = readme
            .split_once(START)
            .expect("README.md has no table start");
        let (_, after) = rest.split_once(END).expect("README.md has no table end");
        let expected = format!("{before}{START}{}{END}{after}", table());
        if std::env::var_os("COMPAT_README").is_some() {
            std::fs::write(&path, &expected).unwrap();
            return;
        }
        let hint = "run COMPAT_README=1 cargo test -p reproit-cli readme_table";
        assert!(
            readme == expected,
            "README.md is not the same as compat.json: {hint}"
        );
    }
}
