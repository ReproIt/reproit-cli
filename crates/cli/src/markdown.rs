//! `reproit check --markdown`: a GitHub step summary of the check results. It shows the same
//! reports that `--json` prints, which hold only masked values.

use std::fmt::Write;

use reproit_record::ErrorIdentity;

use crate::replay::Report;
use crate::tally::{Checked, Replayed, Subject, Tally};

/// The summary of the checks of one run.
#[must_use]
pub fn summary(checked: &[Checked]) -> String {
    let count = |subject| checked.iter().filter(|c| c.subject() == subject).count();
    let sockets: u64 = checked.iter().map(Checked::upstream_sockets).sum();
    let Tally { pass, fails, diverged, errors } = Tally::of(checked);
    let traces = match count(Subject::Trace) {
        0 => String::new(),
        n => format!(", {n} traces"),
    };
    let mut out = format!(
        "## Repro It: {}\n\nVerified {} bug checks, {} success flows{traces}. upstream_sockets: \
         {sockets}\n\n| pass | regression | diverged | error |\n|---:|---:|---:|---:|\n| {pass} | \
         {fails} | {diverged} | {errors} |\n",
        if pass == checked.len() { "all checks pass" } else { "checks failed" },
        count(Subject::Bug),
        count(Subject::Success),
    );
    for check in checked.iter().filter(|c| !c.passed()) {
        let verdict = check.verdict().map_or("error", |v| v.name());
        let (id, details) = match &check.replayed {
            Replayed::Capture(Ok(report)) => {
                (report.name.clone().unwrap_or_else(|| report.id.to_string()), details(report))
            }
            Replayed::Trace(Ok(run)) => {
                (check.label.clone(), run.summary.lines().map(str::to_owned).collect())
            }
            Replayed::Capture(Err(message)) | Replayed::Trace(Err(message)) => {
                (check.label.clone(), vec![message.clone()])
            }
        };
        let body = details.join("\n").replace("```", "'''");
        let _ = write!(out, "\n### {verdict}: `{id}`\n\n```text\n{body}\n```\n");
    }
    out
}

fn details(report: &Report) -> Vec<String> {
    if let Some(behavior) = &report.behavior {
        return behavior.items();
    }
    if let Some(div) = &report.diverged {
        let key = div["actual"]["key"].as_str().unwrap_or("?");
        return vec![format!("a call had no recorded reply: {key}")];
    }
    let status = report.status.map_or("no status".to_owned(), |s| format!("status {s}"));
    match &report.error {
        Some(ErrorIdentity { kind, message, .. }) => vec![format!("{status}: {kind}: {message}")],
        None => vec![status],
    }
}
