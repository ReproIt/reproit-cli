//! `reproit init` for a Python app (`pyproject.toml`). The SDK runner
//! `python -m reproit.serve MODULE:APP` starts the app in production and in
//! replay, so init edits no source: it finds the ASGI app and writes the
//! start command.

use std::path::{Path, PathBuf};

/// Files read to find the app, and the size of each.
const FILES: usize = 2_000;
const FILE_BYTES: u64 = 1 << 20;
const MAKERS: [&str; 2] = ["FastAPI(", "Starlette("];
const SKIPPED: [&str; 5] = [".venv", "venv", "tests", "node_modules", "__pycache__"];

pub const NOTES: [&str; 2] = [
    "start the app with python -m reproit.serve MODULE:APP and the uvicorn options, \
     such as --host 0.0.0.0 --port 8000",
    "run the CLI in the environment of the app, such as uv run reproit <id>, so that \
     python finds the SDK",
];
pub const ADD_SDK: &str = "add the SDK: uv add reproit-sdk";

/// The start command when exactly one ASGI app is found.
pub fn start(dir: &Path) -> Option<String> {
    match apps(dir).as_slice() {
        [one] => Some(format!("python -m reproit.serve {one}")),
        _ => None,
    }
}

/// `MODULE:APP` for each top-level `APP = FastAPI(...)` or `Starlette(...)`
/// in a `.py` file of the project root or of a folder one level below it. A
/// `src/` folder is not part of the module name.
pub fn apps(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for (path, module) in python_files(dir).into_iter().take(FILES) {
        let small = std::fs::metadata(&path).is_ok_and(|m| m.len() <= FILE_BYTES);
        let Some(text) = std::fs::read_to_string(&path).ok().filter(|_| small) else {
            continue;
        };
        found.extend(
            text.lines()
                .filter_map(app_name)
                .map(|app| format!("{module}:{app}")),
        );
    }
    found.sort();
    found.dedup();
    found
}

/// The files and their module names, sorted so the result is stable.
fn python_files(dir: &Path) -> Vec<(PathBuf, String)> {
    let entries = |dir: &Path| {
        let read = std::fs::read_dir(dir).into_iter().flatten().flatten();
        read.map(|entry| entry.path()).collect::<Vec<_>>()
    };
    let mut files = Vec::new();
    for path in entries(dir) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let name = name.unwrap_or_default();
        if !path.is_dir() {
            files.extend(stem(&path).map(|stem| (path.clone(), stem)));
        } else if !name.starts_with('.') && !SKIPPED.contains(&name.as_str()) {
            for inner in entries(&path) {
                let module = |stem: String| match (stem.as_str(), name.as_str()) {
                    (_, "src") => stem,
                    ("__init__", _) => name.clone(),
                    _ => format!("{name}.{stem}"),
                };
                files.extend(stem(&inner).map(|s| (inner.clone(), module(s))));
            }
        }
    }
    files.sort();
    files
}

/// The stem of a `.py` file.
fn stem(path: &Path) -> Option<String> {
    let stem = path
        .extension()
        .filter(|e| *e == "py")
        .and(path.file_stem())?;
    Some(stem.to_string_lossy().into_owned())
}

/// `app` of `app = FastAPI(...)`, or of `app: FastAPI = FastAPI(...)`.
fn app_name(line: &str) -> Option<&str> {
    let (name, value) = line.split_once('=')?;
    let name = name.split(':').next()?.trim_end();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let valid =
        !name.is_empty() && name.chars().all(word) && !line.starts_with(char::is_whitespace);
    let value = value.trim_start();
    (valid && MAKERS.iter().any(|maker| value.starts_with(maker))).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_asgi_app_at_the_top_level_of_a_module() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("main.py"),
            "from fastapi import FastAPI\napp = FastAPI()\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src/shop")).unwrap();
        std::fs::create_dir_all(dir.path().join(".venv")).unwrap();
        std::fs::write(dir.path().join(".venv/x.py"), "app = FastAPI()\n").unwrap();
        assert_eq!(apps(dir.path()), ["main:app"]);
        assert_eq!(
            start(dir.path()).unwrap(),
            "python -m reproit.serve main:app"
        );
        std::fs::create_dir_all(dir.path().join("api")).unwrap();
        let inner = "def make():\n    app = FastAPI()\napi: Starlette = Starlette(routes=[])\n";
        std::fs::write(dir.path().join("api/__init__.py"), inner).unwrap();
        assert_eq!(apps(dir.path()), ["api:api", "main:app"]);
        assert_eq!(start(dir.path()), None);
    }
}
