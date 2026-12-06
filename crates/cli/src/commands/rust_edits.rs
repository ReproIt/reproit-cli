//! `reproit init` for Rust: in a copy of the project, clippy with the ban list
//! reports each banned call and type, and init rewrites it to its replacement
//! until clippy reports none, the rule that CI enforces. Then it prints the
//! diff and copies the changed files back after confirmation.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::app::wait_up_to;
use crate::commands::coverage;
use crate::commands::init::{
    Args, BUILD_RS, Prompt, RUST_BANNED_TYPES, RUST_BANS, bans, clippy_toml, has_dependency, write,
};
use crate::error::CliError;

const PASSES: usize = 8;
const COPY_FILES: usize = 20_000;
/// A larger source file is not edited.
const SOURCE_BYTES: u64 = 4 << 20;
const CARGO_OUTPUT_BYTES: u64 = 256 << 20;
/// A first clippy run builds every dependency.
const CARGO_TIME: Duration = Duration::from_mins(30);
/// The SDK crate of the same build as this CLI (decision 237).
const SDK_DEPENDENCY: &str = concat!("reproit = \"", env!("REPROIT_BUILD_VERSION"), "\"");

/// One reported ban or rustc fix: a byte range in a project file.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Span {
    file: PathBuf,
    start: usize,
    end: usize,
    line: u64,
    column: u64,
}

/// A reported range in a `use` item, and its replacement.
type Leaf<'a> = (usize, usize, &'a str);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

impl Edit {
    fn new(start: usize, end: usize, text: String) -> Edit {
        Edit { start, end, text }
    }
}

/// The parts of `cargo clippy --message-format=json` that init reads.
#[derive(Default)]
struct Report {
    /// Each ban as the banned path and its span.
    bans: BTreeSet<(Span, String)>,
    /// Each unused import message, with the span of each unused name.
    unused: BTreeSet<((PathBuf, String), Span)>,
    errors: Vec<String>,
}

/// Makes the edits and asks before it applies them. `Some` stops init with
/// that exit code: a dry run, or edits that were not applied.
pub fn run(
    args: &Args,
    manifest: &str,
    json: bool,
    prompt: Prompt,
) -> Result<Option<ExitCode>, CliError> {
    let (dir, dry_run) = (args.dir.as_path(), args.dry_run);
    let work = tempfile::tempdir().map_err(|e| CliError::io("temporary directory", &e))?;
    // A workspace member inherits from the root manifest and can name other
    // members by path, so clippy needs the whole workspace in the copy.
    let (root, prefix) = workspace_of(dir, work.path())?;
    copy_tree(&root, &work.path().join("project"), &mut 0)?;
    let copy = work.path().join("project").join(&prefix);
    let formatted = cargo(&copy, work.path(), &["fmt", "--all", "--check"]).unwrap_or(false);
    let mut touched = BTreeSet::new();
    let notes = setup(&copy, manifest, args.sdk_path.as_deref(), &mut touched)?;
    let unfixed = fix_bans(&copy, &prefix, work.path(), &mut touched)?;
    if formatted && !cargo(&copy, work.path(), &["fmt", "--all"])? {
        return Err(cargo_error(work.path(), "cargo fmt"));
    }
    let changed: Vec<&PathBuf> = touched
        .iter()
        .filter(|rel| std::fs::read(dir.join(rel)).ok() != std::fs::read(copy.join(rel)).ok())
        .collect();
    let out = |text: &str| {
        if json {
            eprintln!("{text}");
        } else {
            println!("{text}");
        }
    };
    let diff = diff(dir, work.path(), &prefix, &changed);
    if !diff.is_empty() {
        out(&diff);
    }
    notes.iter().chain(&unfixed).for_each(|line| out(line));
    let apply = !changed.is_empty() && !dry_run && (args.yes || confirm(&out, prompt)?);
    if apply {
        for rel in &changed {
            let target = dir.join(rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| CliError::io(parent.display(), &e))?;
            }
            std::fs::copy(copy.join(rel), &target).map_err(|e| CliError::io(rel.display(), &e))?;
        }
    }
    if !unfixed.is_empty() {
        let reason = format!("{} banned uses need a manual edit", unfixed.len());
        return Err(CliError::Usage(reason));
    }
    Ok(match (dry_run, apply || changed.is_empty()) {
        (true, _) => Some(ExitCode::SUCCESS),
        (false, true) => None,
        (false, false) => Some(ExitCode::FAILURE),
    })
}

/// Asks on a terminal. Without one, it changes nothing and says how to apply.
fn confirm(out: &impl Fn(&str), prompt: Prompt) -> Result<bool, CliError> {
    let Some(answer) = prompt.ask("Apply these changes? [y/N] ") else {
        out("Nothing changed: no terminal to confirm. Run reproit init --yes to apply.");
        return Ok(false);
    };
    Ok(matches!(answer?.trim(), "y" | "Y" | "yes"))
}

/// The workspace root of the project at `dir`, and the path of `dir` in it.
/// A project that is its own root, or that cargo cannot place, gets an empty
/// path.
fn workspace_of(dir: &Path, work: &Path) -> Result<(PathBuf, PathBuf), CliError> {
    let own = || (dir.to_path_buf(), PathBuf::new());
    let args = ["locate-project", "--workspace", "--message-format", "plain"];
    if !cargo(dir, work, &args)? {
        return Ok(own());
    }
    let manifest = PathBuf::from(cargo_output(work)?.trim());
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    let root = manifest.parent().and_then(canonical);
    let place = root.zip(canonical(dir)).and_then(|(root, dir)| {
        let prefix = dir.strip_prefix(&root).ok()?.to_path_buf();
        Some((root, prefix))
    });
    Ok(place.unwrap_or_else(own))
}

/// Copies the project without build output, version control, or captures.
fn copy_tree(from: &Path, to: &Path, count: &mut usize) -> Result<(), CliError> {
    std::fs::create_dir_all(to).map_err(|e| CliError::io(to.display(), &e))?;
    let entries = std::fs::read_dir(from).map_err(|e| CliError::io(from.display(), &e))?;
    for entry in entries {
        let entry = entry.map_err(|e| CliError::io(from.display(), &e))?;
        let name = entry.file_name();
        let kind = entry.file_type();
        let kind = kind.map_err(|e| CliError::io(name.display(), &e))?;
        if [".git", "target", ".reproit", "node_modules"].contains(&name.to_str().unwrap_or("")) {
            continue;
        }
        *count += 1;
        if *count > COPY_FILES {
            let reason = format!("the project has more than {COPY_FILES} files");
            return Err(CliError::Usage(reason));
        }
        if kind.is_dir() {
            copy_tree(&entry.path(), &to.join(&name), count)?;
        } else if !(kind.is_symlink() && entry.path().is_dir()) {
            std::fs::copy(entry.path(), to.join(&name))
                .map_err(|e| CliError::io(entry.path().display(), &e))?;
        }
    }
    Ok(())
}

/// The edits that the ban list does not find: the dependency, `clippy.toml`,
/// `build.rs`, `init!` in `main`, and the error log layer. Returns notes for
/// the edits it cannot make.
fn setup(
    copy: &Path,
    manifest: &str,
    sdk_path: Option<&Path>,
    touched: &mut BTreeSet<PathBuf>,
) -> Result<Vec<String>, CliError> {
    let mut edit = |rel: &str, text: Option<String>| -> Result<(), CliError> {
        if let Some(text) = text {
            write(&copy.join(rel), &text)?;
            touched.insert(PathBuf::from(rel));
        }
        Ok(())
    };
    edit("Cargo.toml", with_dependency(manifest, sdk_path))?;
    let absent = |rel: &str| !copy.join(rel).exists();
    let clippy = absent("clippy.toml").then(|| clippy_toml(manifest, uses_mysql_pool(copy)));
    edit("clippy.toml", clippy)?;
    let custom = |l: &str| {
        l.trim()
            .strip_prefix("build")
            .is_some_and(|r| r.trim().starts_with('='))
    };
    let builds = absent("build.rs") && !manifest.lines().any(custom);
    edit("build.rs", builds.then(|| BUILD_RS.to_owned()))?;
    let mut notes = Vec::new();
    let main = read_source(&copy.join("src/main.rs")).ok();
    match main.as_deref().map(with_init) {
        Some(Some(text)) => edit("src/main.rs", Some(text))?,
        Some(None) => {}
        None => notes.push("note: add reproit::init!() as the first statement of main".into()),
    }
    if has_dependency(manifest, "tracing-subscriber") && !log_layer(copy, &mut edit)? {
        notes.push("note: add .with(reproit::log::Layer) to your tracing subscriber".into());
    }
    Ok(notes)
}

/// The manifest with the SDK dependency, or `None` when it has one.
fn with_dependency(manifest: &str, sdk_path: Option<&Path>) -> Option<String> {
    // Only `[dependencies]` counts: a `[patch]` may also name the crate.
    let table: toml::Table = toml::from_str(manifest).ok()?;
    let dependencies = table.get("dependencies");
    if dependencies.is_some_and(|d| d.get("reproit").is_some()) {
        return None;
    }
    let line = match sdk_path {
        Some(path) => format!(
            "reproit = {{ path = {} }}",
            toml::Value::from(path.to_string_lossy().as_ref())
        ),
        None => SDK_DEPENDENCY.to_owned(),
    };
    Some(match manifest.find("[dependencies]\n") {
        Some(at) => {
            let (head, tail) = manifest.split_at(at + "[dependencies]\n".len());
            format!("{head}{line}\n{tail}")
        }
        None => format!("{}\n[dependencies]\n{line}\n", manifest.trim_end()),
    })
}

/// `main` with `reproit::init!()` first. `None` when it has it or has no
/// `fn main`.
fn with_init(main: &str) -> Option<String> {
    if main.contains("reproit::init!") {
        return None;
    }
    let found = Regex::new(r"\bfn\s+main\s*\(\s*\)[^{]*\{")
        .ok()?
        .find(main)?;
    let (head, tail) = main.split_at(found.end());
    Some(format!("{head}\n    reproit::init!();{tail}"))
}

/// Adds the layer to the first `registry()` chain in `src`. False when no
/// file has a registry that ends with `.init()` or `.try_init()`.
fn log_layer(
    copy: &Path,
    edit: &mut impl FnMut(&str, Option<String>) -> Result<(), CliError>,
) -> Result<bool, CliError> {
    for rel in rust_files(&copy.join("src"), "src")? {
        let text = read_source(&copy.join(&rel))?;
        if text.contains("reproit::log::Layer") {
            return Ok(true);
        }
        let Some(registry) = text.find("registry()") else {
            continue;
        };
        let rest = &text[registry..];
        let ends = [".init()", ".try_init()"].map(|end| rest.find(end));
        let Some(at) = ends.into_iter().flatten().min() else {
            continue;
        };
        let (head, tail) = text.split_at(registry + at);
        // The line break and indent before `.init()` repeat after the layer.
        let space = &head[head.trim_end().len()..];
        let layer = format!("{head}.with(reproit::log::Layer){space}{tail}");
        edit(&rel.to_string_lossy(), Some(layer))?;
        return Ok(true);
    }
    Ok(false)
}

/// True when a Rust file in `src` names `MySqlPool`: a workspace member can
/// take the `mysql` feature of `sqlx` from its workspace.
pub(crate) fn uses_mysql_pool(dir: &Path) -> bool {
    let files = rust_files(&dir.join("src"), "src").unwrap_or_default();
    let text = |rel: &PathBuf| read_source(&dir.join(rel)).unwrap_or_default();
    files.iter().any(|rel| text(rel).contains("MySqlPool"))
}

/// The `.rs` files under `dir`, as paths that start with `rel`, at most
/// `COPY_FILES` of them.
fn rust_files(dir: &Path, rel: &str) -> Result<Vec<PathBuf>, CliError> {
    let (mut files, mut pending) = (Vec::new(), vec![(dir.to_owned(), PathBuf::from(rel))]);
    while let Some((dir, rel)) = pending.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| CliError::io(dir.display(), &e))?;
        for entry in entries.flatten().take(COPY_FILES) {
            let (path, rel) = (entry.path(), rel.join(entry.file_name()));
            if path.is_dir() {
                pending.push((path, rel));
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(rel);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Runs clippy and rewrites what it reports until it reports no ban that
/// init can fix. Returns one line for each ban that is left.
fn fix_bans(
    copy: &Path,
    prefix: &Path,
    work: &Path,
    touched: &mut BTreeSet<PathBuf>,
) -> Result<Vec<String>, CliError> {
    let table = ban_table();
    let mut known_unused: Option<HashSet<(PathBuf, String)>> = None;
    for _ in 0..PASSES {
        let report = clippy(copy, prefix, work)?;
        if let Some(error) = report.errors.first() {
            return Err(CliError::Build(format!("cargo clippy failed: {error}")));
        }
        let known = known_unused
            .get_or_insert_with(|| report.unused.iter().map(|(key, _)| key.clone()).collect());
        let fixable = report.bans.iter().filter_map(|(span, banned)| {
            let replacement = table.get(banned).filter(|r| !r.starts_with('~'))?;
            Some((span, replacement.as_str()))
        });
        let mut edits = plan(copy, fixable)?;
        if edits.is_empty() {
            // Imports that only the rewritten calls used.
            let unused = report.unused.iter().filter(|(key, _)| !known.contains(key));
            edits = plan(copy, unused.map(|(_, span)| (span, "")))?;
        }
        if edits.is_empty() {
            return Ok(report.bans.iter().map(|ban| unfixed(ban, &table)).collect());
        }
        for (rel, edits) in edits {
            let path = copy.join(&rel);
            write(&path, &apply(&read_source(&path)?, edits))?;
            touched.insert(rel);
        }
    }
    let reason = format!("the edits did not settle after {PASSES} clippy passes");
    Err(CliError::Build(reason))
}

fn unfixed((span, banned): &(Span, String), table: &BTreeMap<String, String>) -> String {
    let use_instead = table.get(banned).map_or("", |r| r.trim_start_matches('~'));
    let place = format!("{}:{}:{}", span.file.display(), span.line, span.column);
    format!("{place}: {banned} needs a manual edit: use {use_instead}")
}

fn ban_table() -> BTreeMap<String, String> {
    let rows = bans(RUST_BANS).chain(bans(RUST_BANNED_TYPES));
    rows.map(|[path, _, replacement]| (path.to_owned(), replacement.to_owned()))
        .collect()
}

/// The edits for one pass, by file: each span to its replacement path. An
/// empty replacement removes an import.
fn plan<'a>(
    copy: &Path,
    spans: impl Iterator<Item = (&'a Span, &'a str)>,
) -> Result<BTreeMap<PathBuf, Vec<Edit>>, CliError> {
    let mut by_file: BTreeMap<&Path, Vec<Leaf<'a>>> = BTreeMap::new();
    for (span, replacement) in spans {
        let leaves = by_file.entry(&span.file).or_default();
        leaves.push((span.start, span.end, replacement));
    }
    let mut plans = BTreeMap::new();
    for (rel, leaves) in by_file {
        let edits = file_edits(&read_source(&copy.join(rel))?, &leaves);
        if !edits.is_empty() {
            plans.insert(rel.to_owned(), edits);
        }
    }
    Ok(plans)
}

/// The edits for the reported ranges of one file, without overlaps.
fn file_edits(text: &str, spans: &[Leaf<'_>]) -> Vec<Edit> {
    let items = use_items(text);
    let mut in_items: BTreeMap<(usize, usize), Vec<Leaf<'_>>> = BTreeMap::new();
    let mut paths = Vec::new();
    for &(start, end, replacement) in spans {
        let Some(found) = text.get(start..end) else {
            continue;
        };
        if let Some(&item) = items.iter().find(|(s, e)| *s <= start && end <= *e) {
            let leaves = in_items.entry(item).or_default();
            leaves.push((start, end, replacement));
        } else if !replacement.is_empty() && !method_name(text, start, found) {
            let replacement = same_pool(found, replacement);
            paths.push(Edit::new(start, end, replaced_path(found, &replacement)));
        }
    }
    // A name that a rewritten `use` imports resolves to the replacement once
    // the new `use` is in, so it stays as it is.
    let leaves = in_items.values().flatten();
    let imported: HashSet<&str> = leaves.map(|l| leaf_name(&text[l.0..l.1])).collect();
    paths.retain(|edit| !imported.contains(&text[edit.start..edit.end]));
    let items = in_items.into_iter().map(|((start, end), leaves)| {
        let indent = &text[text[..start].rfind('\n').map_or(0, |at| at + 1)..start];
        let lines = rewrite_use(&text[start..end], start, &leaves);
        if lines.is_empty() {
            // The whole line goes.
            let end = end + usize::from(text[end..].starts_with('\n'));
            return Edit::new(start - indent.len(), end, String::new());
        }
        Edit::new(start, end, lines.join(&format!("\n{indent}")))
    });
    let mut edits: Vec<Edit> = paths.into_iter().chain(items).collect();
    edits.sort_by_key(|edit| (edit.start, std::cmp::Reverse(edit.end)));
    let mut last_end = 0;
    edits.retain(|edit| {
        let keep = edit.start >= last_end;
        if keep {
            last_end = edit.end;
        }
        keep
    });
    edits
}

/// True for the name in `.name(`: a method call has no path to rewrite, and
/// the type rewrite moves it. A `.` that ends a comment does not count.
fn method_name(text: &str, start: usize, found: &str) -> bool {
    let before = text[..start].trim_end();
    let line = before.rsplit('\n').next().unwrap_or("");
    !found.contains("::") && before.ends_with('.') && !line.contains("//")
}

/// The byte ranges of the `use` items, from `use` or `pub` to `;`.
fn use_items(text: &str) -> Vec<(usize, usize)> {
    let pattern = r"(?m)^[ \t]*((?:pub(?:\([^)]*\))?\s+)?use\s[^;]*;)";
    let Ok(regex) = Regex::new(pattern) else {
        return Vec::new();
    };
    let found = regex.captures_iter(text).filter_map(|c| c.get(1));
    found.map(|m| (m.start(), m.end())).collect()
}

/// The pool types of `reproit::sqlx`, by name.
const POOLS: [(&str, &str); 4] = [
    ("PgPool", "reproit::sqlx::PgPool"),
    ("MySqlPool", "reproit::sqlx::MySqlPool"),
    ("PgPoolOptions", "reproit::sqlx::postgres::PgPoolOptions"),
    ("MySqlPoolOptions", "reproit::sqlx::mysql::MySqlPoolOptions"),
];

/// `PgPool::connect` and `MySqlPool::connect` are one banned method,
/// `sqlx::Pool::connect`, with the Postgres replacement. A pool method
/// keeps the pool type that the app wrote.
fn same_pool(found: &str, replacement: &str) -> String {
    let path = found
        .split('<')
        .next()
        .unwrap_or(found)
        .trim_end_matches(':');
    let mut segments = path.rsplit("::").map(str::trim);
    let (Some(method), Some(written)) = (segments.next(), segments.next()) else {
        return replacement.to_owned();
    };
    let is_pool_method = |(_, pool): &&(&str, &str)| replacement == format!("{pool}::{method}");
    let written = POOLS.iter().find(|(name, _)| *name == written);
    match written {
        Some((_, pool)) if POOLS.iter().any(|p| is_pool_method(&p)) => format!("{pool}::{method}"),
        _ => replacement.to_owned(),
    }
}

/// The path at a reported span with its generic arguments kept:
/// `jwt::decode::<Claims>` becomes `reproit::crypto::decode::<Claims>`.
fn replaced_path(found: &str, replacement: &str) -> String {
    let generics = found.find('<').map_or("", |at| {
        &found[found[..at].strip_suffix("::").map_or(at, str::len)..]
    });
    format!("{replacement}{generics}")
}

/// A `use` item with each reported leaf moved to its own `use` of the
/// replacement, as lines. A leaf keeps its name, so the code that uses it
/// compiles. A leaf without a replacement is only removed. No lines means
/// the item goes.
fn rewrite_use(item: &str, item_start: usize, leaves: &[Leaf<'_>]) -> Vec<String> {
    let vis = &item[..item.find("use").unwrap_or(0)];
    let (mut kept, mut added) = (item.to_owned(), Vec::new());
    let alias = Regex::new(r"^\s+as\s+\w+").ok();
    let mut leaves = leaves.to_vec();
    leaves.sort_by_key(|leaf| std::cmp::Reverse(leaf.0));
    for (start, end, replacement) in leaves {
        let (start, mut end) = (start - item_start, end - item_start);
        let whole = start == 0 && end == item.len();
        if whole {
            end -= 1;
        }
        end += alias
            .as_ref()
            .and_then(|a| a.find(&item[end..]))
            .map_or(0, |m| m.end());
        let leaf = &item[if whole { vis.len() + 3 } else { start }..end];
        let name = leaf_name(leaf);
        if !replacement.is_empty() {
            let same = replacement.rsplit("::").next() == Some(name);
            let alias = if same {
                String::new()
            } else {
                format!(" as {name}")
            };
            added.push(format!("{vis}use {replacement}{alias};"));
        }
        if whole {
            kept.clear();
            continue;
        }
        let after = kept[end..].trim_start();
        let removed = if let Some(rest) = after.strip_prefix(',') {
            start..kept.len() - rest.trim_start().len()
        } else {
            kept[..start]
                .trim_end()
                .strip_suffix(',')
                .map_or(start, str::len)..end
        };
        kept.replace_range(removed, "");
    }
    let empty = Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?use\s*(?:[\w:]*::\{\s*\})?\s*;$");
    if empty.is_ok_and(|regex| regex.is_match(&kept)) {
        kept.clear();
    }
    added.sort();
    std::iter::once(kept)
        .chain(added)
        .filter(|line| !line.is_empty())
        .collect()
}

/// The name a `use` leaf brings in: its alias, else its last segment.
fn leaf_name(leaf: &str) -> &str {
    let (path, alias) = leaf.split_once(" as ").unwrap_or((leaf, ""));
    let alias = alias.trim().trim_end_matches(';').trim();
    let last = path.trim().trim_end_matches(';').rsplit("::").next();
    match alias {
        "" => last.unwrap_or(""),
        alias => alias,
    }
}

fn apply(text: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.start));
    edits.dedup_by_key(|edit| edit.start);
    let mut text = text.to_owned();
    let mut limit = text.len();
    for edit in edits {
        if edit.end <= limit && text.is_char_boundary(edit.start) && text.is_char_boundary(edit.end)
        {
            text.replace_range(edit.start..edit.end, &edit.text);
            limit = edit.start;
        }
    }
    text
}

/// One clippy pass over every target. Spans outside the project are not
/// the app's code, so they are left out. In a workspace member, cargo checks
/// only that member and names its files from the workspace root, under
/// `prefix`.
fn clippy(copy: &Path, prefix: &Path, work: &Path) -> Result<Report, CliError> {
    let all = prefix.as_os_str().is_empty().then_some("--workspace");
    let args = ["clippy", "--all-targets", "--message-format=json"];
    let args: Vec<&str> = args.into_iter().chain(all).collect();
    let success = cargo(copy, work, &args)?;
    let output = cargo_output(work)?;
    let mut report = Report::default();
    let messages = output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let messages: Vec<Value> = messages
        .filter(|m| m["reason"] == "compiler-message")
        .collect();
    // Lints at deny level fail the run with messages. A run without any
    // failed before it compiled (a dependency that cannot be fetched).
    if !success && messages.is_empty() {
        return Err(cargo_error(work, "cargo clippy"));
    }
    for message in &messages {
        read_message(&message["message"], copy, prefix, &mut report);
    }
    Ok(report)
}

fn read_message(message: &Value, copy: &Path, prefix: &Path, report: &mut Report) {
    let code = message["code"]["code"].as_str().unwrap_or("");
    let text = message["message"].as_str().unwrap_or("");
    let spans = message["spans"].as_array().map_or(&[][..], Vec::as_slice);
    let primary = spans
        .iter()
        .find(|s| s["is_primary"] == true)
        .and_then(|s| span(s, copy, prefix));
    if code.starts_with("clippy::disallowed_") {
        let banned = text.split('`').nth(1).unwrap_or("").to_owned();
        report.bans.extend(primary.map(|span| (span, banned)));
    } else if code == "unused_imports" {
        // One message can name several imports, each with a primary span.
        let names = spans.iter().filter(|s| s["is_primary"] == true);
        for name in names.filter_map(|s| span(s, copy, prefix)) {
            report
                .unused
                .insert(((name.file.clone(), text.to_owned()), name));
        }
    } else if message["level"] == "error"
        && !code.starts_with(|c: char| c.is_ascii_lowercase())
        && !text.starts_with("aborting due to")
    {
        let place = primary.map(|s| format!("{}:{}: ", s.file.display(), s.line));
        report
            .errors
            .push(format!("{}{text}", place.unwrap_or_default()));
    }
}

fn span(value: &Value, copy: &Path, prefix: &Path) -> Option<Span> {
    // Cargo names a file from the workspace root.
    let file = Path::new(value["file_name"].as_str()?);
    let file = file.strip_prefix(prefix).ok()?.to_path_buf();
    let inside = file.is_relative() && copy.join(&file).is_file();
    inside.then_some(Span {
        file,
        start: usize::try_from(value["byte_start"].as_u64()?).ok()?,
        end: usize::try_from(value["byte_end"].as_u64()?).ok()?,
        line: value["line_start"].as_u64()?,
        column: value["column_start"].as_u64()?,
    })
}

/// Runs cargo in the copy with its own target directory, so the project is
/// never written, and returns whether it succeeded. Stdout goes to a file, so
/// a large output cannot block it.
fn cargo(copy: &Path, work: &Path, args: &[&str]) -> Result<bool, CliError> {
    let file = |name: &str| File::create(work.join(name)).map_err(|e| CliError::io(name, &e));
    let mut command = Command::new("cargo");
    command.args(args).current_dir(copy).stdin(Stdio::null());
    command.env("CARGO_TARGET_DIR", work.join("target"));
    command
        .stdout(file("cargo.out")?)
        .stderr(file("cargo.err")?);
    let what = format!("cargo {}", args[0]);
    let mut child = command.spawn().map_err(|e| CliError::io(&what, &e))?;
    let Some(status) = wait_up_to(&mut child, CARGO_TIME) else {
        let _ = child.kill();
        let _ = child.wait();
        let reason = format!("{what} did not finish in {CARGO_TIME:?}");
        return Err(CliError::Usage(reason));
    };
    Ok(status.success())
}

fn cargo_error(work: &Path, what: &str) -> CliError {
    let log = std::fs::read(work.join("cargo.err")).unwrap_or_default();
    let log = String::from_utf8_lossy(&log[log.len().saturating_sub(4_096)..]).into_owned();
    CliError::Build(format!("{what} failed: {}", log.trim()))
}

fn cargo_output(work: &Path) -> Result<String, CliError> {
    let file = File::open(work.join("cargo.out")).map_err(|e| CliError::io("cargo output", &e))?;
    let mut text = String::new();
    let read = file.take(CARGO_OUTPUT_BYTES).read_to_string(&mut text);
    read.map_err(|e| CliError::io("cargo output", &e))?;
    Ok(text)
}

/// A unified diff of each changed file, from `git diff --no-index`. Without
/// git it lists the files.
fn diff(dir: &Path, work: &Path, prefix: &Path, changed: &[&PathBuf]) -> String {
    let mut out = String::new();
    for rel in changed {
        let old = dir.join(rel);
        let old_arg = if old.exists() {
            let copy = work.join("old").join(rel);
            let _ = copy.parent().map(std::fs::create_dir_all);
            let _ = std::fs::copy(&old, &copy);
            Path::new("old").join(rel)
        } else {
            PathBuf::from("/dev/null")
        };
        let new_arg = Path::new("project").join(prefix).join(rel);
        let run = Command::new("git")
            .args(["diff", "--no-index", "--no-color", "--"])
            .args([&old_arg, &new_arg])
            .current_dir(work)
            .output();
        match run {
            Ok(output) if output.status.code() == Some(1) => {
                let text = String::from_utf8_lossy(&output.stdout);
                let copy = Path::new("project").join(prefix).join("");
                let copy = copy.to_string_lossy();
                let text = text.replace(&format!(" a/{copy}"), " a/");
                let text = text.replace(" a/old/", " a/");
                out.push_str(&text.replace(&format!(" b/{copy}"), " b/"));
            }
            _ => out.extend(["changed: ", &rel.to_string_lossy(), "\n"]),
        }
    }
    out
}

fn read_source(path: &Path) -> Result<String, CliError> {
    coverage::read(path, SOURCE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spans of each `needle` in `text`, with its replacement.
    fn spans<'a>(text: &str, found: &[(&str, &'a str)]) -> Vec<Leaf<'a>> {
        let at = |needle: &str| text.find(needle).expect("needle in text");
        found
            .iter()
            .map(|(n, r)| (at(n), at(n) + n.len(), *r))
            .collect()
    }

    fn edited(text: &str, found: &[(&str, &str)]) -> String {
        apply(text, file_edits(text, &spans(text, found)))
    }

    /// With no one to ask, nothing is applied and init says how to apply.
    #[test]
    fn without_a_terminal_the_edits_are_not_applied() {
        let said = std::cell::RefCell::new(Vec::new());
        let out = |line: &str| said.borrow_mut().push(line.to_owned());
        assert!(!confirm(&out, Prompt::Never).unwrap());
        assert_eq!(
            said.into_inner(),
            ["Nothing changed: no terminal to confirm. Run reproit init --yes to apply."]
        );
    }

    #[test]
    fn a_path_call_keeps_its_generic_arguments() {
        let found = "jsonwebtoken::decode::<Claims>";
        assert_eq!(
            replaced_path(found, "reproit::crypto::decode"),
            "reproit::crypto::decode::<Claims>"
        );
        assert_eq!(
            replaced_path("Utc::now", "reproit::time::utc"),
            "reproit::time::utc"
        );
    }

    #[test]
    fn a_whole_use_item_becomes_a_use_of_the_replacement() {
        let text = "use sqlx::PgPool;\nfn f(_: PgPool) {}\n";
        let out = edited(text, &[("use sqlx::PgPool;", "reproit::sqlx::PgPool")]);
        assert_eq!(out, "use reproit::sqlx::PgPool;\nfn f(_: PgPool) {}\n");
    }

    #[test]
    fn a_use_leaf_keeps_its_alias() {
        let text = "pub use redis::Client as Redis;\n";
        let out = edited(
            text,
            &[("pub use redis::Client as Redis;", "reproit::redis::Client")],
        );
        assert_eq!(out, "pub use reproit::redis::Client as Redis;\n");
    }

    #[test]
    fn a_group_leaf_moves_to_its_own_use_with_its_comma() {
        let text = "use jsonwebtoken::{DecodingKey, Header, Validation};\n";
        let out = edited(text, &[("DecodingKey", "reproit::crypto::DecodingKey")]);
        assert_eq!(
            out,
            "use jsonwebtoken::{Header, Validation};\nuse reproit::crypto::DecodingKey;\n"
        );
        // The last leaf takes the comma before it.
        let text = "use a::{B, C};\n";
        let c = text.find('C').expect("C");
        let out = apply(text, file_edits(text, &[(c, c + 1, "x::C")]));
        assert_eq!(out, "use a::{B};\nuse x::C;\n");
    }

    #[test]
    fn an_emptied_group_is_dropped_and_a_rename_gets_an_alias() {
        let text = "    use sqlx::postgres::{PgPool, PgRow};\n";
        let out = edited(
            text,
            &[
                ("PgPool", "reproit::sqlx::PgPool"),
                ("PgRow", "reproit::Row"),
            ],
        );
        assert_eq!(
            out,
            "    use reproit::Row as PgRow;\n    use reproit::sqlx::PgPool;\n"
        );
    }

    #[test]
    fn query_with_and_its_arguments_change_only_paths() {
        let table = ban_table();
        for name in ["query_with", "query_as_with", "query_scalar_with"] {
            assert_eq!(
                table[&format!("sqlx::{name}")],
                format!("reproit::sqlx::{name}")
            );
        }
        let arguments = "reproit::sqlx::postgres::PgArguments";
        assert_eq!(table["sqlx::postgres::PgArguments"], arguments);
        let text = "use sqlx::postgres::{PgArguments, PgPool};\n\
            fn f(a: A) { sqlx::query_as_with::<_, R, _>(\"\", a); }\n";
        let found = [
            ("PgArguments", arguments),
            (
                "sqlx::query_as_with::<_, R, _>",
                "reproit::sqlx::query_as_with",
            ),
        ];
        assert_eq!(
            edited(text, &found),
            "use sqlx::postgres::{PgPool};\nuse reproit::sqlx::postgres::PgArguments;\n\
             fn f(a: A) { reproit::sqlx::query_as_with::<_, R, _>(\"\", a); }\n"
        );
    }

    #[test]
    fn transaction_names_change_only_paths() {
        let table = ban_table();
        let names = [
            ("sqlx::Transaction", "Transaction"),
            ("sqlx::pool::PoolConnection", "PoolConnection"),
            ("sqlx::PgConnection", "PgConnection"),
            ("sqlx::MySqlConnection", "MySqlConnection"),
            ("sqlx::Executor", "Executor"),
        ];
        for (banned, name) in names {
            assert_eq!(table[banned], format!("reproit::sqlx::{name}"));
        }
        let text = "use sqlx::{Executor, Postgres, Transaction};\n\
            async fn f(tx: &mut Transaction<'_, Postgres>) { sqlx::query(\"\").execute(&mut **tx); }\n";
        let found = [
            ("Executor", "reproit::sqlx::Executor"),
            ("Transaction", "reproit::sqlx::Transaction"),
            ("sqlx::query", "reproit::sqlx::query"),
        ];
        assert_eq!(
            edited(text, &found),
            "use sqlx::{Postgres};\nuse reproit::sqlx::Executor;\nuse reproit::sqlx::Transaction;\n\
             async fn f(tx: &mut Transaction<'_, Postgres>) \
             { reproit::sqlx::query(\"\").execute(&mut **tx); }\n"
        );
    }

    #[test]
    fn mysql_names_change_only_paths_and_a_pool_keeps_its_type() {
        let table = ban_table();
        for name in ["MySqlPoolOptions", "MySqlArguments", "MySqlQueryResult"] {
            let mysql = format!("reproit::sqlx::mysql::{name}");
            assert_eq!(table[&format!("sqlx::mysql::{name}")], mysql);
        }
        assert_eq!(table["sqlx::MySqlPool"], "reproit::sqlx::MySqlPool");
        let connect = table["sqlx::Pool::connect"].as_str();
        let text = "use sqlx::MySqlPool;\nasync fn f() { MySqlPool::connect(u).await; }\n";
        let found = [
            ("use sqlx::MySqlPool;", "reproit::sqlx::MySqlPool"),
            ("MySqlPool::connect", connect),
        ];
        assert_eq!(
            edited(text, &found),
            "use reproit::sqlx::MySqlPool;\n\
             async fn f() { reproit::sqlx::MySqlPool::connect(u).await; }\n"
        );
        // Postgres keeps its replacement, and other calls do not change.
        let pg = "reproit::sqlx::PgPool::connect";
        assert_eq!(same_pool("sqlx::PgPool::connect", connect), pg);
        assert_eq!(same_pool("PgPool::connect", connect), pg);
        let options = table["sqlx::pool::PoolOptions::connect"].as_str();
        let mysql_options = "reproit::sqlx::mysql::MySqlPoolOptions::connect";
        assert_eq!(
            same_pool("MySqlPoolOptions::connect", options),
            mysql_options
        );
        assert_eq!(same_pool("Pool::connect", connect), connect);
        assert_eq!(
            same_pool("MySqlPool::connect", "reproit::redis::cmd"),
            "reproit::redis::cmd"
        );
    }

    #[test]
    fn a_source_that_names_mysql_pool_uses_sqlx_mysql() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!uses_mysql_pool(dir.path()));
        std::fs::create_dir_all(dir.path().join("src/db")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        assert!(!uses_mysql_pool(dir.path()));
        let db = "pub type Db = sqlx::MySqlPool;\n";
        std::fs::write(dir.path().join("src/db/mod.rs"), db).unwrap();
        assert!(uses_mysql_pool(dir.path()));
    }

    #[test]
    fn an_unused_import_without_replacement_is_removed() {
        let text = "use a::B;\nuse sqlx::{Row, query};\nfn f() {}\n";
        let found = [("use a::B;", ""), ("Row", "")];
        assert_eq!(edited(text, &found), "use sqlx::{query};\nfn f() {}\n");
    }

    #[test]
    fn method_calls_and_imported_names_are_left_alone() {
        // `.send()` moves with the client type, and `query` resolves to the
        // replacement once the `use` is rewritten.
        let text = "use sqlx::query;\nasync fn f() { query(\"\").send().await; } // ends.\n";
        let found = [
            ("use sqlx::query;", "reproit::sqlx::query"),
            ("query(", "x"),
        ];
        let mut spans = spans(text, &found);
        spans[1].1 -= 1;
        let send = text.find("send").expect("send");
        spans.push((send, send + 4, "reproit::http::RequestBuilder::send"));
        let out = apply(text, file_edits(text, &spans));
        assert_eq!(
            out,
            text.replacen("use sqlx::query;", "use reproit::sqlx::query;", 1)
        );
        assert!(!method_name("// see x.\nsend", 11, "send"));
    }

    #[test]
    fn overlapping_spans_keep_the_longer_edit() {
        let text = "let c = redis::Client::open(url);";
        let found = [
            ("redis::Client::open", "reproit::redis::Client::open"),
            ("redis::Client", "y"),
        ];
        assert_eq!(
            edited(text, &found),
            "let c = reproit::redis::Client::open(url);"
        );
    }

    #[test]
    fn init_goes_first_in_main_once() {
        let main = "#[tokio::main]\nasync fn main() -> Result<(), E> {\n    run()\n}\n";
        let out = with_init(main).expect("main found");
        assert!(out.contains("-> Result<(), E> {\n    reproit::init!();\n    run()"));
        assert_eq!(with_init(&out), None);
        assert_eq!(with_init("fn other() {}"), None);
    }

    #[test]
    fn the_dependency_is_added_once_to_dependencies() {
        let manifest = "[package]\nname = \"a\"\n\n[dependencies]\nserde = \"1\"\n";
        let out = with_dependency(manifest, Some(Path::new("sdk"))).expect("added");
        assert!(out.contains("[dependencies]\nreproit = { path = \"sdk\" }\nserde"));
        assert_eq!(with_dependency(&out, None), None);
        // A patch entry is not a dependency.
        let patched = format!("{manifest}\n[patch.crates-io]\nreproit = {{ path = \"x\" }}\n");
        assert!(with_dependency(&patched, None).is_some_and(|m| m.contains(SDK_DEPENDENCY)));
        // With no SDK path, the SDK is the crate of this build's version.
        let added: toml::Table = toml::from_str(&with_dependency(manifest, None).unwrap()).unwrap();
        let version = added["dependencies"]["reproit"].as_str();
        assert_eq!(version, Some(env!("REPROIT_BUILD_VERSION")));
    }

    /// In a workspace member, cargo names files from the workspace root. A
    /// span in the member is read from the member, and a span in another
    /// member is not the app's code.
    #[test]
    fn a_member_span_is_read_from_the_member() {
        let root = tempfile::tempdir().unwrap();
        let member = root.path().join("examples/app");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(member.join("src/main.rs"), "fn main() {}\n").unwrap();
        let value = |file: &str| {
            serde_json::json!({ "file_name": file, "byte_start": 0, "byte_end": 2,
                "line_start": 1, "column_start": 1 })
        };
        let prefix = Path::new("examples/app");
        let found = span(&value("examples/app/src/main.rs"), &member, prefix).unwrap();
        assert_eq!(found.file, Path::new("src/main.rs"));
        assert!(span(&value("crates/other/src/lib.rs"), &member, prefix).is_none());
        let own = span(&value("src/main.rs"), &member, Path::new("")).unwrap();
        assert_eq!(own.file, Path::new("src/main.rs"));
    }
}
