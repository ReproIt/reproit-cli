//! `reproit export <id>`: a capture as a file that needs no key and holds no private data, and the
//! commands that read such a file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use reproit_engine::Redactor;
use reproit_record::{Capture, CaptureId, Kind};
use serde_json::json;

use crate::answers::{self, AnswerArgs};
use crate::commands::{Done, done};
use crate::project::Project;
use crate::replay::{self, Report, Verdict};
use crate::show;
use crate::values::{self, Overrides};

mod catalog;
pub mod file;
mod mysql;
mod pg;
mod redis;
mod scrub;
mod scrubber;
mod text;

pub use scrub::scrub;
pub use scrubber::Keep;

const LOST: &str = "exported capture no longer reproduces the failure; use --keep-column or \
                    --keep-value to preserve the minimal trigger";

pub struct Options {
    pub out: Option<PathBuf>,
    pub keep: Keep,
    pub verify: bool,
}

/// Writes the scrubbed capture `id`, and replays the file to show that it still fails.
///
/// # Errors
/// The capture does not load, a part of it cannot be made safe, or the file cannot be written.
pub async fn export(project: &Project, id: &CaptureId, options: &Options) -> Result<Done> {
    let capture = match project.load_capture(id).await {
        Err(_) if project.check_path(id).is_file() => project.load_check(id)?,
        loaded => loaded?,
    };
    let redact = &project.config.redact;
    let (mut clean, scrubber) = scrub(&capture, &redact.fields, &redact.headers, &options.keep)?;
    let path = options.out.clone().unwrap_or_else(|| PathBuf::from(format!("{id}.cap")));
    ensure!(file::is_path(&path.to_string_lossy()), "--out must end with .cap");
    file::write(&path, &file::encode(clean.clone())?)?;
    let shown = path.display();
    let mut lines = vec![format!("wrote {shown}")];
    let mut code = 0;
    let mut verified = None;
    if !options.verify {
        lines.push("not verified: --no-verify".to_owned());
    } else if project.config.app.command.is_empty() {
        let why = "`[app] command` in .reproit/config.toml is empty";
        lines.push(format!("not verified: {why}"));
    } else {
        let run = verify(project, &path, &capture).await;
        verified = Some(run.is_ok());
        match run {
            Ok(report) => {
                // The app raised this message on synthetic data, so it can go into the file.
                let error = report.error.as_ref();
                let message = error.and_then(|error| scrubber.clean_message(&error.message));
                if let Some(message) = message {
                    set_message(&mut clean, message);
                    file::write(&path, &file::encode(clean)?)?;
                }
                let (result, sockets) = (report.result.name(), report.upstream_sockets);
                lines.push(format!("verified: {result}, upstream_sockets: {sockets}"));
            }
            Err(why) => {
                code = 1;
                lines.extend([format!("not verified: {why:#}"), LOST.to_owned()]);
            }
        }
    }
    lines.push(format!("Run 'reproit show {shown}' and inspect the file before sharing publicly."));
    let json = json!({"path": path, "verified": verified});
    Ok(Done { json, text: lines.join("\n"), code })
}

fn set_message(capture: &mut Capture, message: String) {
    let outcome = &mut capture.outcome;
    match (&mut outcome.error, &mut outcome.capture_reason) {
        (Some(error), _) => error.message = message,
        (None, Some(reason)) => *reason = message,
        (None, None) => {}
    }
}

/// Replays the file as another person would, and compares the result with the recorded failure.
async fn verify(project: &Project, path: &Path, recorded: &Capture) -> Result<Report> {
    let project = Project::portable(Some(project.root.clone()))?;
    let report = replay::replay(&project, file::read(path)?, BTreeMap::new(), false).await?;
    let want = if recorded.kind == Kind::Success { Verdict::Pass } else { Verdict::StillFails };
    let (result, status) = (report.result.name(), report.status);
    ensure!(report.result == want, "the replay is {result}, and not {}", want.name());
    ensure!(report.different_failure.is_none(), "the replay fails in another way");
    let same = recorded.kind == Kind::Success || status == Some(recorded.outcome.status);
    ensure!(same, "the status is {status:?}, and not {}", recorded.outcome.status);
    ensure!(report.upstream_sockets == 0, "the replay opened an upstream connection");
    Ok(report)
}

/// `reproit <file.cap>`: replays an exported file. The app command comes from `argv`, else from
/// the config of the current folder, and never from the file.
///
/// # Errors
/// The file or an answer does not load, or the app does not start.
pub async fn replay_file(
    path: &Path,
    answers: &AnswerArgs,
    values: &Overrides,
    diff: bool,
    (debug, argv): (bool, Vec<String>),
) -> Result<Done> {
    let mut capture = file::read(path)?;
    let mut project = Project::portable(None)?;
    if !argv.is_empty() {
        project.config.app.command.clone_from(&argv);
    }
    project.debug(debug.then_some(argv));
    ensure!(
        !project.config.app.command.is_empty(),
        "there is no app command. Run this in the folder of the app, where .reproit/config.toml \
         has `[app] command`, or add it: reproit {} -- <cmd>...",
        path.display()
    );
    values::apply(&mut capture.ticks, values)?;
    let id = format!("reproit {} ", capture.id);
    let answers = answers::load_answers(answers)?;
    let mut done = done(&replay::replay(&project, capture, answers, diff).await?);
    // The commands in the output name the capture by its ID, which only a sink knows.
    let name = format!("reproit {} ", path.display());
    done.text = done.text.replace(&id, &name);
    if let Some(diverged) = done.json.get_mut("diverged").and_then(|d| d.as_object_mut()) {
        for value in diverged.values_mut() {
            if let Some(text) = value.as_str() {
                *value = text.replace(&id, &name).into();
            }
        }
    }
    Ok(done)
}

/// `reproit show <file.cap>`, which needs no project.
///
/// # Errors
/// The file does not load.
pub fn show_file(path: &Path, full: bool) -> Result<Done> {
    let mut json = show::view(file::read(path)?, &Redactor::new(&[], &[]), full);
    json["source"] = "exported file".into();
    Ok(Done { text: show::render(&json), json, code: 0 })
}
