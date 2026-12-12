//! `reproit init --check`: classifies each direct dependency in the lockfile
//! against `compat.json`, the versions CI tests, and tests the sink. It fails
//! on unhooked I/O and on a failed sink step, and warns on file reads.

use crate::stdout::outln;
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
use crate::key_file;

const COMPAT: &str = include_str!("../../../../compat.json");
/// The lockfile of a large app is a few MiB.
const MAX_FILE_BYTES: u64 = 64 << 20;
const LOCKFILES: &str = "Cargo.lock package-lock.json pnpm-lock.yaml yarn.lock bun.lock uv.lock";
const UNHOOKED: &str = "does I/O that Repro It does not record";
const NPM_ONLY: &str = "is not supported: init --check reads package-lock.json from npm";

#[derive(Deserialize)]
struct Compat {
    rust: Sdk,
    node: Sdk,
    python: Sdk,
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
    /// The unhooked library this one hooks, as the pg adapter does `@prisma/client`.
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
    tested: Option<String>,
}

/// Direct dependencies as (name, version), and the lockfile they come from.
type Found = Result<(PathBuf, Vec<(String, String)>), CliError>;
type Steps = Vec<(&'static str, Result<(), String>)>;

fn compat() -> Compat {
    serde_json::from_str(COMPAT).expect("compat.json is valid, a test checks it")
}

/// `mask_key` is the check of `REPROIT_REDACT_KEY` in this environment:
/// without a valid key the SDK does not record (decision 222).
pub fn run(dir: &Path, json: bool, mask_key: Result<(), String>) -> Result<ExitCode, CliError> {
    let (mut report, failed) = check(dir, json, None)?;
    let off = |error| format!("record mode stays off: {error}");
    let mask_key = mask_key.err().map(off);
    if let (false, Some(error)) = (json, &mask_key) {
        outln!("error: {error}");
    }
    report["mask_key"] = json!({ "name": "REPROIT_REDACT_KEY", "error": mask_key });
    report["ok"] = json!(!failed && mask_key.is_none());
    let sink = init::sink_of(&dir.join(FILE_NAME)).ok().flatten();
    let rule = sink.and_then(|sink| retention::lifecycle(&sink));
    let shown = |(rule, apply): &(Value, String)| json!({ "rule": rule, "apply": apply });
    report["lifecycle"] = rule.as_ref().map(shown).unwrap_or_default();
    let _ = print(json, &report, |_| {
        if let Some((rule, apply)) = &rule {
            retention::print_lifecycle(rule, apply);
        }
    });
    Ok(ExitCode::from(u8::from(failed || mask_key.is_some())))
}

/// Runs the checks: the report, and true when one failed. Text prints at once.
/// The sink test opens with `new_key`, the key that `init` made in this run, not
/// with `REPROIT_PRIVATE_KEY`, which can hold the key of another project.
pub fn check(dir: &Path, json: bool, new_key: Option<&str>) -> Result<(Value, bool), CliError> {
    let dir = std::fs::canonicalize(dir).map_err(|e| CliError::io(dir.display(), &e))?;
    let mut native = None;
    let (sdk, (lockfile, mut found)) = if dir.join("Cargo.toml").is_file() {
        (compat().rust, cargo_dependencies(&dir)?)
    } else if dir.join("package.json").is_file() {
        native = missing_platform_package(&dir, &node_platform());
        (compat().node, npm_dependencies(&dir)?)
    } else if dir.join("pyproject.toml").is_file() {
        (compat().python, uv_dependencies(&dir)?)
    } else {
        return Err(no_project(&dir));
    };
    found.sort();
    let dependencies = classify(&sdk, found);
    let (store, steps) = test_sink(&dir, new_key);
    // A file read is a warning, not a failure: a file that the app ships reads the same in replay.
    let file_reads = file_reads::scan(&dir);
    let failed = dependencies.iter().any(|d| d.status == Status::Unhooked)
        || steps.iter().any(|(_, result)| result.is_err())
        || native.is_some();
    let step = |(step, result): (_, Result<_, _>)| json!({ "step": step, "error": result.err() });
    let steps: Vec<_> = steps.into_iter().map(step).collect();
    if !json {
        if let Some(error) = &native {
            outln!("error: {error}");
        }
        text(&lockfile, &dependencies, &store, &steps);
        if !file_reads.reads.is_empty() {
            outln!("File reads:");
            for read in &file_reads.reads {
                let (file, line, call) = (&read.file, read.line, &read.call);
                outln!("  warning: {file}:{line}: {call} reads a file");
            }
            if file_reads.more > 0 {
                outln!("  warning: {} more file reads", file_reads.more);
            }
            outln!("  {}", file_reads::ADVICE.join("\n  "));
        }
    }
    let report = json!({ "lockfile": lockfile, "dependencies": dependencies, "native": native,
        "sink": store, "steps": steps, "file_reads": file_reads, "ok": !failed });
    Ok((report, failed))
}

fn text(lockfile: &Path, dependencies: &[Dependency], store: &str, steps: &[Value]) {
    outln!("Dependencies in {}:", lockfile.display());
    let mut others = Vec::new();
    for dependency in dependencies {
        let (name, version) = (&dependency.name, &dependency.version);
        let tested = dependency.tested.as_deref().unwrap_or_default();
        match dependency.status {
            Status::Hooked => outln!("  hooked        {name} {version}"),
            Status::OutOfRange => outln!("  out of range  {name} {version}: CI tests {tested}"),
            Status::Unhooked => outln!("  not hooked    {name} {version}: {UNHOOKED}"),
            Status::Other => others.push(name.as_str()),
        }
    }
    let others = others.join(", ");
    if !others.is_empty() {
        outln!("  other         {others}: not on the hooked or the unhooked I/O list");
    }
    outln!("Sink test, {store}:");
    for step in steps {
        let error = step["error"].as_str().map(|e| format!("failed: {e}"));
        let name = step["step"].as_str().unwrap_or_default();
        outln!("  {name:<6}  {}", error.as_deref().unwrap_or("ok"));
    }
    if !steps.iter().any(|step| step["step"] == "unseal") {
        outln!("  unseal  not tested: no key in {PRIVATE_KEY} or a key file");
    }
}

/// Each direct dependency with its status. A hooked version is in range from
/// the oldest tested one up to the semver break after the newest.
fn classify(sdk: &Sdk, found: Vec<(String, String)>) -> Vec<Dependency> {
    let covers = |(name, _): &(String, String)| sdk.hooked.get(name)?.covers.clone();
    let covered: Vec<String> = found.iter().filter_map(covers).collect();
    // The SDK itself is neither a hooked library nor an unknown one.
    let not_sdk = |(n, _): &(String, String)| !matches!(n.as_str(), "@reproit/sdk" | "reproit");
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
    found.into_iter().filter(not_sdk).map(dependency).collect()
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
    let parsed = (parse(version), parse(&tested.oldest), parse(&tested.newest));
    matches!(parsed, (Some(v), Some(old), Some(new)) if old <= v && line(v) <= line(new))
}

/// Runs the four sink steps against `[sink]`, or the local store when there
/// is none. A sink that cannot open is one failed step.
fn test_sink(dir: &Path, new_key: Option<&str>) -> (String, Steps) {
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
        .ok_or_else(|| SinkError::Failed(format!("{PUBLIC_KEY} is not set: run `reproit init`")));
    let sealed = sealed.and_then(|key| sealed_round_trip(&store, &Seal::parse(key)?));
    let keys = new_key.map_or_else(|| key_file::keys(public_key), |key| Ok(Some(key.into())));
    let keys = keys.map_err(|e| e.to_string()).transpose();
    let opened = sealed.as_ref().ok().zip(keys).map(|(sealed, keys)| {
        let plain = Opener::parse(Some(&keys?)).and_then(|keys| keys.open(sealed));
        let same = (plain.map_err(|e| e.to_string())? == SEALED_BODY).then_some(());
        same.ok_or_else(|| "the opened object is different".into())
    });
    steps.push(("seal", sealed.map(drop).map_err(|e| e.to_string())));
    steps.extend(opened.map(|opened| ("unseal", opened)));
    (name, steps)
}

const SEALED_BODY: &[u8] = b"{\"check\":\"sealed\"}";

fn sealed_round_trip(store: &Store, seal: &Seal) -> Result<Vec<u8>, SinkError> {
    let key = format!("check/sealed-{}.json", std::process::id());
    store.put(&key, &seal.seal(SEALED_BODY)?)?;
    let read = store.get(&key)?;
    store.delete(&key)?;
    read.ok_or_else(|| SinkError::Failed("the sealed object written is not found".into()))
}

fn lockfile(dir: &Path) -> Option<PathBuf> {
    let lockfiles = |up: &Path| LOCKFILES.split(' ').map(|name| up.join(name)).collect();
    let all: Vec<Vec<PathBuf>> = dir.ancestors().map(lockfiles).collect();
    all.into_iter().flatten().find(|path| path.is_file())
}

/// A manifest or lockfile read up to `MAX_FILE_BYTES` and parsed by `parse`. A parse error
/// never quotes the file: a manifest line can hold a token, such as one in a git URL.
fn parsed<T>(path: &Path, parse: fn(&str) -> Result<T, String>) -> Result<T, CliError> {
    let text = read(path, MAX_FILE_BYTES)?;
    parse(&text).map_err(|e| CliError::Usage(format!("{}: {e}", path.display())))
}

fn toml_value(text: &str) -> Result<toml::Value, String> {
    toml::from_str(text).map_err(|e| reproit_record::config::toml_error(text, &e))
}

/// A `serde_json` error names the line and column, never the text.
fn json_value(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| e.to_string())
}

fn field<'a>(value: &'a toml::Value, key: &str) -> &'a str {
    let text = value.get(key).and_then(toml::Value::as_str);
    text.unwrap_or_default()
}

/// The direct `[dependencies]` of the package in `dir`, with their versions
/// in `Cargo.lock`. Path dependencies are the app's own code.
fn cargo_dependencies(dir: &Path) -> Found {
    let manifest: toml::Value = parsed(&dir.join("Cargo.toml"), toml_value)?;
    let package = manifest.get("package").map(|p| field(p, "name"));
    let no_package = || CliError::Usage("Cargo.toml has no [package]: run in its member".into());
    let package = package.ok_or_else(no_package)?;
    let targets = manifest.get("target").and_then(toml::Value::as_table);
    let target_tables = targets.into_iter().flat_map(toml::Table::values);
    let tables = target_tables.filter_map(|t| t.get("dependencies"));
    let tables = manifest.get("dependencies").into_iter().chain(tables);
    let entries = tables.filter_map(toml::Value::as_table).flatten();
    let names = entries.map(|(key, v)| v.get("package").and_then(|p| p.as_str()).unwrap_or(key));
    let lock_path = lockfile(dir).filter(|path| path.ends_with("Cargo.lock"));
    let no_lock = || CliError::Usage("no Cargo.lock: run cargo generate-lockfile".into());
    let lock_path = lock_path.ok_or_else(no_lock)?;
    let lock: toml::Value = parsed(&lock_path, toml_value)?;
    let packages = lock.get("package").and_then(toml::Value::as_array);
    let packages = packages.map_or(&[][..], Vec::as_slice);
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
    let package: Value = parsed(&dir.join("package.json"), json_value)?;
    let lock_path = lockfile(dir).filter(|path| !path.ends_with("Cargo.lock"));
    let no_lock = || CliError::Usage("no package-lock.json: run npm install".into());
    let lock_path = lock_path.ok_or_else(no_lock)?;
    if !lock_path.ends_with("package-lock.json") {
        let reason = format!("{} {NPM_ONLY}", lock_path.display());
        return Err(CliError::Usage(reason));
    }
    let lock: Value = parsed(&lock_path, json_value)?;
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
    for name in sections.iter().flatten().flat_map(|section| section.keys()) {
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

/// The `[project] dependencies` of `pyproject.toml`, with their versions in
/// `uv.lock`. Names compare in their normal form (PEP 503).
fn uv_dependencies(dir: &Path) -> Found {
    let project: toml::Value = parsed(&dir.join("pyproject.toml"), toml_value)?;
    let lock_path = lockfile(dir).filter(|path| path.ends_with("uv.lock"));
    let no_lock = || CliError::Usage("no uv.lock: run uv lock".into());
    let lock_path = lock_path.ok_or_else(no_lock)?;
    let lock: toml::Value = parsed(&lock_path, toml_value)?;
    let normal = |name: &str| name.to_ascii_lowercase().replace(['_', '.'], "-");
    let requirements = project.get("project").and_then(|p| p.get("dependencies"));
    let requirements = requirements
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice);
    let packages = lock.get("package").and_then(toml::Value::as_array);
    let mut found = Vec::new();
    for requirement in requirements
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r.as_str())
    {
        let end = requirement.find(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)));
        let name = normal(&requirement[..end.unwrap_or(requirement.len())]);
        let entry = packages
            .into_iter()
            .flatten()
            .find(|p| normal(field(p, "name")) == name);
        let missing = format!("{name} is not in uv.lock: run uv lock");
        let entry = entry.ok_or(CliError::Usage(missing))?;
        // An editable or path package is the app's own code.
        if entry
            .get("source")
            .and_then(|s| s.get("registry"))
            .is_some()
        {
            found.push((name, field(entry, "version").to_owned()));
        }
    }
    Ok((lock_path, found))
}

/// The npm name of this machine, as `src/platform.ts` of the SDK gives it.
fn node_platform() -> String {
    use std::env::consts::{ARCH, OS};
    let os = OS.replace("macos", "darwin").replace("windows", "win32");
    let arch = ARCH.replace("x86_64", "x64").replace("aarch64", "arm64");
    match os.as_str() {
        "linux" if cfg!(target_env = "musl") => format!("linux-{arch}-musl"),
        "linux" => format!("linux-{arch}-gnu"),
        _ => format!("{os}-{arch}"),
    }
}

/// The SDK's error when its platform package, beside it, in it, or a source build in
/// `native/`, is not installed (trial 15: npm ci skipped it, and nothing was recorded).
fn missing_platform_package(dir: &Path, platform: &str) -> Option<String> {
    let mut ups = dir.ancestors().map(|up| up.join("node_modules/@reproit"));
    let reproit = ups.find(|modules| modules.join("sdk").is_dir())?;
    let (sdk, name) = (reproit.join("sdk"), format!("sdk-{platform}"));
    let nested = sdk.join("node_modules/@reproit").join(&name);
    let source_build = sdk.join(format!("native/reproit.{platform}.node"));
    if reproit.join(&name).exists() || nested.exists() || source_build.exists() {
        return None;
    }
    let package = read(&sdk.join("package.json"), MAX_FILE_BYTES).unwrap_or_default();
    let package: Value = serde_json::from_str(&package).unwrap_or_default();
    let version = package["version"].as_str().unwrap_or("latest");
    let spec = format!("@reproit/{name}@{version}");
    Some(format!(
        "@reproit/sdk cannot run on {platform}: the package {spec} is not installed. \
         Fix: run npm install --save-optional {spec}, and install without --omit=optional."
    ))
}

/// The error for a folder that holds no project manifest.
pub(crate) fn no_project(dir: &Path) -> CliError {
    let reason = format!(
        "{} has no Cargo.toml, package.json, or pyproject.toml",
        dir.display()
    );
    CliError::Usage(reason)
}

pub(crate) fn read(path: &Path, limit: u64) -> Result<String, CliError> {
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
        let sdks = [
            ("rust", "crates/sdk/tests"),
            ("node", "sdk-ts"),
            ("python", "sdk-py"),
        ];
        for (sdk, tests) in sdks {
            for (name, entry) in value[sdk]["hooked"].as_object().unwrap() {
                let entry: Tested = serde_json::from_value(entry.clone()).unwrap();
                assert!(in_range(&entry.oldest, &entry), "{sdk} {name}: oldest");
                assert!(in_range(&entry.newest, &entry), "{sdk} {name}: newest");
                // One test, or a list for a library that several tests cover.
                let test = &value[sdk]["hooked"][name]["test"];
                let names = test
                    .as_array()
                    .map_or_else(|| vec![test], |all| all.iter().collect());
                for test in names {
                    let test = test.as_str().unwrap();
                    let file = if sdk == "rust" {
                        format!("{test}.rs")
                    } else {
                        test.to_owned()
                    };
                    assert!(
                        repo.join(tests).join(&file).is_file(),
                        "{sdk} {name}: no test {file}"
                    );
                }
                assert!(
                    value[sdk]["hooked"][name]["io"].is_boolean(),
                    "{sdk} {name}: io"
                );
            }
        }
        let compat = compat();
        for sdk in [&compat.rust, &compat.node, &compat.python] {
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
            ("mongodb", "7.10.0"),
            ("mongodb", "6.18.0"),
        ];
        let statuses: Vec<_> = classify(&compat.node, found(&node))
            .iter()
            .map(|d| d.status)
            .collect();
        assert_eq!(
            statuses,
            [Hooked, OutOfRange, Unhooked, Other, Hooked, OutOfRange]
        );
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
    fn python_versions_come_from_uv_lock_by_their_normal_name() {
        let dir = tempfile::tempdir().unwrap();
        let project = "[project]\nname = \"shop\"\n\
                       dependencies = [\"FastAPI>=0.115\", \"redis_py[hiredis]\", \"shop-core\"]\n";
        write(dir.path(), "pyproject.toml", project);
        let error = uv_dependencies(dir.path()).unwrap_err().to_string();
        assert!(error.contains("no uv.lock"), "{error}");
        let lock = "[[package]]\nname = \"fastapi\"\nversion = \"0.167.0\"\n\
                    source = { registry = \"https://pypi.org/simple\" }\n\
                    [[package]]\nname = \"redis-py\"\nversion = \"5.2.0\"\n\
                    source = { registry = \"https://pypi.org/simple\" }\n\
                    [[package]]\nname = \"shop-core\"\nversion = \"0.1.0\"\n\
                    source = { editable = \"core\" }\n";
        write(dir.path(), "uv.lock", lock);
        let (_, found) = uv_dependencies(dir.path()).unwrap();
        let found: Vec<_> = found.iter().map(|(n, v)| format!("{n} {v}")).collect();
        // The app's own package is not a library.
        assert_eq!(found, ["fastapi 0.167.0", "redis-py 5.2.0"]);
    }

    #[test]
    fn a_node_project_without_its_platform_package_fails_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("packages/api");
        std::fs::create_dir_all(&app).unwrap();
        assert_eq!(missing_platform_package(&app, "linux-x64-gnu"), None);
        write(
            dir.path(),
            "node_modules/@reproit/sdk/package.json",
            r#"{"version": "0.1.0"}"#,
        );
        let error = missing_platform_package(&app, "linux-x64-gnu").unwrap();
        let fix = "npm install --save-optional @reproit/sdk-linux-x64-gnu@0.1.0, and";
        assert!(error.contains(fix), "{error}");
        // npm hoists the package beside the SDK, or nests it in the SDK.
        let nested = "node_modules/@reproit/sdk/node_modules/@reproit/sdk-linux-x64-gnu";
        write(dir.path(), &format!("{nested}/package.json"), "{}");
        assert_eq!(missing_platform_package(&app, "linux-x64-gnu"), None);
        assert!(missing_platform_package(&app, "darwin-arm64").is_some());
        write(
            dir.path(),
            "node_modules/@reproit/sdk-darwin-arm64/package.json",
            "{}",
        );
        assert_eq!(missing_platform_package(&app, "darwin-arm64"), None);
        let platforms = [
            "linux-x64-gnu",
            "linux-x64-musl",
            "linux-arm64-gnu",
            "linux-arm64-musl",
        ];
        let platforms = [&platforms[..], &["darwin-x64", "darwin-arm64", "win32-x64"]].concat();
        assert!(
            platforms.contains(&node_platform().as_str()),
            "{}",
            node_platform()
        );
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
        assert_eq!(run(dir.path(), true, Ok(())).unwrap(), ExitCode::from(1));
        let (_, steps) = test_sink(dir.path(), None);
        let seal = steps.iter().find(|(step, _)| *step == "seal").unwrap();
        assert_eq!(
            seal.1.as_ref().unwrap_err(),
            "[sink] public_key is not set: run `reproit init`"
        );
        let public_key = reproit_engine::sink::seal::generate().0;
        let config = format!("[app]\nstart = \"x\"\n[sink]\npublic_key = \"{public_key}\"\n");
        write(dir.path(), FILE_NAME, &config);
        let (_, steps) = test_sink(dir.path(), None);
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
        assert_eq!(run(dir.path(), true, Ok(())).unwrap(), ExitCode::SUCCESS);
        // A file read is a warning, so the check still passes.
        let server = "const key = readFileSync('/run/secrets/merchant_key');\n";
        write(dir.path(), "server.js", server);
        assert_eq!(file_reads::scan(dir.path()).reads.len(), 1);
        assert_eq!(run(dir.path(), false, Ok(())).unwrap(), ExitCode::SUCCESS);
        write(
            dir.path(),
            "package.json",
            r#"{"dependencies": {"pg": "8", "mongoose": "8"}}"#,
        );
        assert_eq!(run(dir.path(), true, Ok(())).unwrap(), ExitCode::from(1));
        write(dir.path(), "package.json", package);
        // A dir sink under a file cannot be written.
        write(dir.path(), "file", "");
        let config = "[app]\nstart = \"node app.js\"\n[sink]\nurl = \"file/sink\"\n";
        write(dir.path(), FILE_NAME, config);
        assert_eq!(run(dir.path(), true, Ok(())).unwrap(), ExitCode::from(1));
        let (_, steps) = test_sink(dir.path(), None);
        assert!(steps[0].1.is_err(), "{steps:?}");
    }

    /// `init` reports `mysql2` as hooked from 3.0.0, the oldest version
    /// that CI tests. 2.x has no `ConnectionConfig` export, which the hook
    /// needs.
    #[test]
    fn mysql2_is_hooked_from_its_oldest_tested_version() {
        let compat = compat();
        let status = |version: &str| {
            let found = vec![("mysql2".to_owned(), version.to_owned())];
            classify(&compat.node, found)[0].status
        };
        assert_eq!(status("3.26.1"), Status::Hooked);
        assert_eq!(status("2.3.3"), Status::OutOfRange);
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
        for (sdk, title) in [("node", "Node.js"), ("python", "Python"), ("rust", "Rust")] {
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
