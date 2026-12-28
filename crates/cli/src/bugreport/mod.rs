//! `reproit bugreport`: what a maintainer needs to read a problem, and nothing of the app's data.
//!
//! The report is an allowlist. Each part copies the few values that are known to be safe, and no
//! error text is copied, because an error can quote a config line or a recorded value.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use reproit_engine::{EngineError, Redactor};
use reproit_record::{Capture, CaptureId};
use serde_json::{Value, json};

use crate::commands::Done;
use crate::config::{self, Config, DIR, FILE, SinkKind};
use crate::export::file;
use crate::key;
use crate::last_replay::LastReplay;
use crate::project::{Project, parse_id};

mod settings;
mod sql;
mod versions;
mod wire;

pub use sql::skeleton;

/// Writes the report to `out`, or returns it as the text to print. It works without a config, a
/// key, or a capture, and then says what is missing in `errors`.
///
/// # Errors
/// `id` is not a capture ID, or the report cannot be written.
pub async fn run(id: Option<&str>, out: Option<&Path>) -> Result<Done> {
    let file = id.filter(|id| file::is_path(id)).map(|path| file::read(Path::new(path)));
    let file = file.transpose()?;
    let id = match &file {
        Some(capture) => Some(capture.id.clone()),
        None => id.map(parse_id).transpose()?,
    };
    let cwd = std::env::current_dir().context("cannot read the current folder")?;
    let json = report(&cwd, id.as_ref(), file.as_ref()).await;
    let mut text = serde_json::to_string_pretty(&json)?;
    if let Some(path) = out {
        std::fs::write(path, text + "\n")
            .with_context(|| format!("cannot write {}", path.display()))?;
        text = format!("wrote {}. Read it before you share it.", path.display());
    }
    Ok(Done { json, text, code: 0 })
}

async fn report(cwd: &Path, id: Option<&CaptureId>, file: Option<&Capture>) -> Value {
    let root = config::find_root(cwd);
    let mut errors = Vec::new();
    let project = root.clone().and_then(|root| open(root, &mut errors));
    if root.is_none() {
        errors.push(format!("config: there is no {DIR}/{FILE}. Run `reproit init`"));
    }
    let settings = root.as_deref().and_then(|root| settings::read(root, &mut errors));
    let mut report = json!({
        "reproit_version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "dependencies": versions::read(root.as_deref().unwrap_or(cwd)),
        "config": settings,
        "health": health(project.as_ref(), &mut errors).await,
    });
    if let Some(file) = file {
        report["capture"] = wire::capture(file, "exported file", &Redactor::new(&[], &[]));
    } else if let Some(id) = id {
        report["capture"] = capture(project.as_ref(), id, &mut errors).await;
    }
    report["replay_verdict"] = json!(replay_verdict(project.as_ref(), id, &mut errors));
    report["errors"] = errors.into();
    report
}

/// The project, or the reason why each part of it does not load.
fn open(root: PathBuf, errors: &mut Vec<String>) -> Option<Project> {
    let (config, key) = (Config::load(&root).is_ok(), key::cipher(&root).is_ok());
    if !config {
        errors.push(format!("config: {DIR}/{FILE} is not valid"));
    }
    if !key {
        let found = std::env::var_os(key::ENV).is_some() || root.join(DIR).join(key::FILE).exists();
        let state = if found { "not valid" } else { "missing" };
        errors.push(format!("key: the capture key is {state}"));
    }
    let project = Project::at(root).ok();
    if config && key && project.is_none() {
        errors.push("sink: a credential variable of the sink is not set".to_owned());
    }
    project
}

/// The counters that `reproit proxy` saved. Only a local sink is read, so that a report without a
/// capture ID opens no connection.
async fn health(project: Option<&Project>, errors: &mut Vec<String>) -> Value {
    let Some(project) = project.filter(|p| p.config.sink.kind == SinkKind::Local) else {
        return Value::Null;
    };
    match project.store.load_stats().await {
        Ok(stats) => json!(stats),
        Err(err) => {
            errors.push(format!("health: {}", reason(&err)));
            Value::Null
        }
    }
}

/// The latest replay on this machine, when it is one of the capture `id` or no ID is given.
fn replay_verdict(
    project: Option<&Project>,
    id: Option<&CaptureId>,
    errors: &mut Vec<String>,
) -> Option<LastReplay> {
    // The error can quote the file, so only a fixed text is reported.
    let last = LastReplay::load(&project?.last_replay_path()).unwrap_or_else(|_| {
        errors.push("replay: the saved result of the latest replay is not valid".to_owned());
        None
    });
    last.filter(|last| id.is_none_or(|id| *id == last.capture_id))
}

async fn capture(project: Option<&Project>, id: &CaptureId, errors: &mut Vec<String>) -> Value {
    let Some(project) = project else { return Value::Null };
    let (loaded, source) = match project.store.load(id).await {
        Err(_) if project.check_path(id).is_file() => {
            let kept = project.load_check(id).map_err(|_| "the kept check does not open");
            (kept, "kept check")
        }
        loaded => (loaded.map_err(|err| reason(&err)), "sink"),
    };
    match loaded {
        Ok(capture) => wire::capture(&capture, source, &project.redactor()),
        Err(why) => {
            errors.push(format!("capture: {why}"));
            eprintln!("reproit: warning: the report has no capture: {why}");
            Value::Null
        }
    }
}

/// The kind of an engine error, without its text.
fn reason(err: &EngineError) -> &'static str {
    match err {
        EngineError::Cipher(_) => "the key does not open it, or the file is damaged",
        EngineError::NotFound(_) => "it is not in the sink or in the kept checks",
        EngineError::Record(_) => "it is not a valid capture of this version",
        EngineError::Io(_) => "a file cannot be read",
        _ => "the sink request failed",
    }
}
