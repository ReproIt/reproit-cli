//! A loader in the app can put the values of a `.env` file over the variables that replay set
//! (`override: true`). So replay adds a guard to Node and Python: when the app reads such a
//! file, the variables that replay controls have their replay values. The file on disk stays as
//! it is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::project::{Project, cache_dir, write_new};

const NODE: &str = include_str!("envfile/guard.cjs");
const PYTHON: &str = include_str!("envfile/sitecustomize.py");
/// The replay values, as a JSON object. They are never written to disk.
const VALUES: &str = "REPROIT_ENV_GUARD";

/// The variables that load the guard, or none when no `.env` file holds a value for a variable in
/// `controlled`. `files` are the entries of the `.env` files.
///
/// # Errors
/// The guard cannot be written, so the app must not run.
pub(crate) fn guard(
    project: &Project,
    files: &[(String, String)],
    controlled: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>> {
    let held =
        |(name, value): &(String, String)| !value.is_empty() && controlled.contains_key(name);
    if !files.iter().any(held) {
        return Ok(Vec::new());
    }
    let dir = cache_dir(&project.root, &project.config).join("guard");
    let dir = std::path::absolute(dir).context("cannot write the guard for .env")?;
    let node = install(&dir.join("node"), "guard.cjs", NODE)?;
    install(&dir.join("python"), "sitecustomize.py", PYTHON)?;
    let inherited = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());

    // Node reads a backslash in quotes as an escape.
    let node = text(&node)?.replace('\\', "\\\\").replace('"', "\\\"");
    let mut options = inherited("NODE_OPTIONS").unwrap_or_default();
    if !options.is_empty() {
        options.push(" ");
    }
    options.push(format!("--require \"{node}\""));

    let own = inherited("PYTHONPATH").unwrap_or_default();
    let paths = std::iter::once(dir.join("python")).chain(std::env::split_paths(&own));
    let paths = std::env::join_paths(paths).context("cannot write the guard for .env")?;

    let values = serde_json::to_string(controlled)?;
    Ok(vec![
        ("NODE_OPTIONS".to_owned(), text(Path::new(&options))?.to_owned()),
        ("PYTHONPATH".to_owned(), text(Path::new(&paths))?.to_owned()),
        (VALUES.to_owned(), values),
    ])
}

fn text(path: &Path) -> Result<&str> {
    path.to_str().context("cannot write the guard for .env: a path is not Unicode")
}

/// Writes `source` as `name` in `dir`. Another replay can load the file at the same time, so it
/// changes in one step.
fn install(dir: &Path, name: &str, source: &str) -> Result<PathBuf> {
    let path = dir.join(name);
    if std::fs::read(&path).is_ok_and(|old| old == source.as_bytes()) {
        return Ok(path);
    }
    let new = dir.join(format!("{name}.{}", std::process::id()));
    let failed = || format!("cannot write the guard for .env, so the app does not run: {name}");
    write_new(&new, source.as_bytes()).with_context(failed)?;
    std::fs::rename(&new, &path).with_context(failed)?;
    Ok(path)
}
