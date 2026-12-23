//! The services of a system, for `reproit trace`, `keep <trace_id>`, and `check`: the
//! `--service name=path[:command]` flags, else `.reproit/system.toml` of the current project.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;

use crate::config::{self, DIR, is_service_name};
use crate::project::Project;

const SYSTEM_FILE: &str = "system.toml";
/// More services than this in one trace is almost always a wrong path or a loop.
const MAX_SERVICES: usize = 32;

/// One service: its name in reports, its project root, and its app command (empty: the
/// `[app] command` of its own config).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceSpec {
    pub name: String,
    pub path: PathBuf,
    pub command: Vec<String>,
}

impl ServiceSpec {
    /// Loads the service's project with its own config, key, and sink.
    ///
    /// # Errors
    /// The path is not a project, or its config or key does not load.
    pub fn open(&self) -> Result<Project> {
        let root = self.path.canonicalize().with_context(|| {
            format!("service {}: {} is not a folder", self.name, self.path.display())
        })?;
        let mut project = Project::at(root).with_context(|| format!("service {}", self.name))?;
        if !self.command.is_empty() {
            project.config.app.command.clone_from(&self.command);
        }
        Ok(project)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SystemFile {
    service: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    path: String,
    #[serde(default)]
    command: Vec<String>,
}

/// Parses `name=path` or `name=path:command words`. The path is relative to `base`.
///
/// # Errors
/// The text does not have that shape.
pub fn parse_flag(base: &Path, text: &str) -> Result<ServiceSpec> {
    let (name, rest) = text
        .split_once('=')
        .with_context(|| format!("--service {text:?} is not name=path[:command]"))?;
    // A Windows path can start with a drive such as `C:\`. Its colon is not the separator.
    let skip = if cfg!(windows) && has_drive(rest) { 2 } else { 0 };
    let (path, command) = match rest[skip..].find(':') {
        Some(at) => (&rest[..skip + at], &rest[skip + at + 1..]),
        None => (rest, ""),
    };
    let command = command.split_whitespace().map(str::to_owned).collect();
    Ok(ServiceSpec { name: name.to_owned(), path: base.join(path), command })
}

fn has_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// The services from the flags, else from `system.toml` of the project at or above `cwd`.
/// `trace` is the trace ID for the command that the error prints.
///
/// # Errors
/// No flags and no system file, or a name, path, or command is not valid.
pub fn load(cwd: &Path, flags: &[String], trace: &str) -> Result<Vec<ServiceSpec>> {
    let services = if flags.is_empty() {
        let missing = || {
            format!(
                "no {DIR}/{SYSTEM_FILE}. Create it (see [[service]] in docs/traces.md), or run: \
                 reproit trace {trace} --service api=."
            )
        };
        let root = config::find_root(cwd).with_context(missing)?;
        let path = root.join(DIR).join(SYSTEM_FILE);
        let text = std::fs::read_to_string(&path).map_err(|err| {
            let context = match err.kind() {
                std::io::ErrorKind::NotFound => missing(),
                _ => format!("no --service flags and cannot read {}", path.display()),
            };
            let not_found = err.kind() == std::io::ErrorKind::NotFound;
            if not_found { anyhow!(context) } else { anyhow::Error::new(err).context(context) }
        })?;
        let file: SystemFile =
            toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        let to_spec =
            |e: Entry| ServiceSpec { name: e.name, path: root.join(e.path), command: e.command };
        file.service.into_iter().map(to_spec).collect()
    } else {
        flags.iter().map(|f| parse_flag(cwd, f)).collect::<Result<Vec<_>>>()?
    };
    validate(&services)?;
    Ok(services)
}

/// The services of `system.toml` with these names, or all of them for none. For callers that
/// must not choose a folder or a command, such as an AI agent over MCP.
///
/// # Errors
/// There is no system file, or a name is not one of its services.
pub fn named(cwd: &Path, names: &[String]) -> Result<Vec<ServiceSpec>> {
    // The `name=path:command` form of the command line would run the command.
    if let Some(bad) = names.iter().find(|n| n.contains(['=', ':'])) {
        bail!("service {bad:?}: give only a service name of {DIR}/{SYSTEM_FILE}, no = or :");
    }
    let mut services = load(cwd, &[], "<trace_id>")?;
    if let Some(bad) = names.iter().find(|n| !services.iter().any(|s| s.name == **n)) {
        bail!("service {bad:?} is not a service of {DIR}/{SYSTEM_FILE}");
    }
    services.retain(|s| names.is_empty() || names.contains(&s.name));
    Ok(services)
}

fn validate(services: &[ServiceSpec]) -> Result<()> {
    if services.is_empty() || services.len() > MAX_SERVICES {
        bail!("a system needs 1 to {MAX_SERVICES} services, not {}", services.len());
    }
    let mut names = BTreeSet::new();
    for service in services {
        if !is_service_name(&service.name) {
            bail!("service name {:?} must be 1 to 64 of A-Z a-z 0-9 _ . -", service.name);
        }
        ensure!(names.insert(&service.name), "service {} is named twice", service.name);
        if service.command.iter().any(String::is_empty) {
            bail!("service {} has an empty command argument", service.name);
        }
    }
    Ok(())
}
