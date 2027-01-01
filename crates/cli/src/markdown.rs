//! `reproit check --markdown`: a GitHub step summary of the check results. It shows the same
//! reports that `--json` prints, which hold only masked values.

use std::fmt::Write;

use reproit_record::{ErrorIdentity, Kind};

use crate::replay::Report;
use crate::tally::{self, Checked, Replayed, Tally};

/// The summary of the checks of one run.
#[must_use]
pub fn summary(checked: &[Checked]) -> String {
    let count = |f: fn(&Replayed) -> bool| checked.iter().filter(|c| f(&c.replayed)).count();
    let success = count(|r| matches!(r, Replayed::Capture(Ok(r)) if r.kind == Kind::Success));
    // A capture that did not load counts as a bug check.
    let bugs = count(|r| matches!(r, Replayed::Capture(_))) - success;
    let traces = match count(|r| matches!(r, Replayed::Trace(_))) {
        0 => String::new(),
        n => format!(", {n} traces"),
    };
    let sockets: u64 = checked.iter().map(Checked::upstream_sockets).sum();
    let Tally { pass, fails, diverged, errors } = Tally::of(checked);
    let title = if pass == checked.len() { "all checks pass" } else { "checks failed" };
    let mut out = format!(
        "## Repro It: {title}\n\nVerified {bugs} bug checks, {success} success flows{traces}. \
         upstream_sockets: {sockets}\n\n| pass | regression | diverged | error |\n\
         |---:|---:|---:|---:|\n| {pass} | {fails} | {diverged} | {errors} |\n",
    );
    if tally::unchanged(checked) > 0 {
        out.push_str(
            "\nA success flow only checks for changes. A pass does not show that the behavior is \
             correct.\n",
        );
    }
    for check in checked {
        for note in check.transaction_notes().lines().filter(|line| !line.is_empty()) {
            let _ = write!(out, "\n- {}: {}\n", check.label, note.trim_start());
        }
    }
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
        let phase = if div["startup"] == true { "startup call" } else { "call" };
        let call = format!("the code made a {phase} that production did not make: {key}");
        let hint = div["hint"].as_str().map(|hint| format!("hint: {hint}"));
        return std::iter::once(call).chain(hint).collect();
    }
    let status = report.status.map_or("no status".to_owned(), |s| format!("status {s}"));
    let status = match &report.error {
        Some(ErrorIdentity { kind, message, .. }) => format!("{status}: {kind}: {message}"),
        None => status,
    };
    let warning = report.warning.as_ref().map(|why| format!("WARNING: {why}"));
    std::iter::once(status).chain(warning).collect()
}
