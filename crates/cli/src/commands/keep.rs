//! `reproit keep`: turns a capture into a kept check in `reproit/kept/`.
//!
//! Keep replays the capture first. A success that is `same` is kept as it
//! is, and one that is `changed` is kept with the new outcome as expected:
//! this is how an intended behavior change is accepted. A failure that
//! `still_fails` is minimized and kept, so the check fails until the bug is
//! fixed. A failure that is `fixed` is kept with the new outcome as expected,
//! so it also becomes a positive check.
//!
//! Kept checks are committed to git, so keep scans each one for unredacted
//! emails, tokens, and keys, refuses a match, and prints the stored fields.

use std::process::ExitCode;
use std::sync::LazyLock;

use regex::Regex;
use reproit_engine::compare::{ReplayEnd, compare};
use reproit_engine::redact::is_masked;
use reproit_record::limits::KEPT_CHECKS;
use reproit_record::{Body, Capture, Input, Label, Verdict};
use serde::Serialize;
use serde_json::Value;

use crate::app::{self, ReplayOptions};
use crate::commands::minimize;
use crate::config::Project;
use crate::error::CliError;
use crate::sink::{self, Source};

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Capture IDs to keep.
    #[arg(required = true)]
    pub ids: Vec<String>,
    #[arg(long)]
    pub no_sandbox: bool,
    #[arg(long)]
    pub no_build: bool,
    /// Keep the capture without shrinking it.
    #[arg(long)]
    pub no_minimize: bool,
}

#[derive(Debug, Serialize)]
pub struct KeepReport {
    pub id: String,
    pub verdict: Verdict,
    pub path: String,
    pub fields: Vec<String>,
    pub prefix_before: usize,
    pub prefix_after: usize,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    if !args.no_build {
        app::build(&project)?;
    }
    let options = ReplayOptions {
        sandbox: !args.no_sandbox,
        ..ReplayOptions::default()
    };
    let mut reports = Vec::new();
    for id in &args.ids {
        let (capture, source) = sink::load(&project, id)?;
        let report = keep_one(&project, capture, &source, &options, !args.no_minimize)?;
        if !json {
            print_report(&report);
        }
        reports.push(report);
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&reports).unwrap_or_default()
        );
    }
    Ok(ExitCode::SUCCESS)
}

pub fn keep_one(
    project: &Project,
    mut capture: Capture,
    source: &Source,
    options: &ReplayOptions,
    shrink: bool,
) -> Result<KeepReport, CliError> {
    let end = app::replay(project, &capture, options)?;
    let comparison = compare(&capture, &end, &project.config.compare.ignore);
    let refuse = |why: &str| CliError::Capture {
        id: capture.id.to_string(),
        reason: format!("not kept: replay gives {}: {why}", comparison.verdict),
    };
    let prefix_before = capture.prefix.len();
    // The verdict the kept check must hold from now on.
    let holds = match (capture.label, comparison.verdict, &end) {
        (Label::Success, Verdict::Same, _) => Verdict::Same,
        (Label::Failure, Verdict::StillFails, _) => Verdict::StillFails,
        (label, Verdict::Changed | Verdict::Fixed, ReplayEnd::Outcome { outcome, .. }) => {
            capture.expected = outcome.clone();
            if label == Label::Failure {
                Verdict::Fixed
            } else {
                Verdict::Same
            }
        }
        _ => return Err(refuse(&comparison.detail)),
    };
    if shrink {
        capture = minimize::shrink(project, &capture, options, holds)?;
    }
    let findings = scan(&capture);
    if !findings.is_empty() {
        return Err(CliError::Capture {
            id: capture.id.to_string(),
            reason: format!(
                "not kept: it holds data that looks secret. Add [redact] rules and record again:\n{}",
                findings.join("\n")
            ),
        });
    }
    let is_new = !matches!(source, Source::Kept(_));
    if is_new && !room_for_another(sink::kept(project)?.len()) {
        return Err(CliError::Usage(format!(
            "this repository already has {KEPT_CHECKS} kept checks: remove some first"
        )));
    }
    let path = sink::write_kept(project, &capture)?;
    Ok(KeepReport {
        id: capture.id.to_string(),
        verdict: comparison.verdict,
        path: path.display().to_string(),
        fields: stored_fields(&capture),
        prefix_before,
        prefix_after: capture.prefix.len(),
    })
}

fn print_report(report: &KeepReport) {
    println!("kept {} ({}) -> {}", report.id, report.verdict, report.path);
    if report.prefix_after != report.prefix_before {
        println!(
            "  minimized prefix: {} -> {} operations",
            report.prefix_before, report.prefix_after
        );
    }
    println!("  stored fields (review before you commit):");
    for field in &report.fields {
        println!("    {field}");
    }
}

/// The request and response data the kept check stores.
fn stored_fields(capture: &Capture) -> Vec<String> {
    let mut fields = Vec::new();
    for operation in capture
        .prefix
        .iter()
        .chain(std::iter::once(&capture.target))
    {
        if let Input::Http {
            method,
            path,
            headers,
            body,
        } = &operation.input
        {
            let names: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
            fields.push(format!(
                "{} {method} {path} headers: {}",
                operation.id,
                names.join(", ")
            ));
            fields.extend(body_fields(&format!("{} request", operation.id), body));
        }
    }
    fields.extend(body_fields("expected response", &capture.expected.body));
    fields
}

fn body_fields(label: &str, body: &Body) -> Vec<String> {
    let Body::Json { value } = body else {
        return Vec::new();
    };
    let mut leaves = Vec::new();
    leaf_values(value, "$", &mut leaves);
    leaves
        .into_iter()
        .map(|(path, value)| {
            let shown = if is_masked(&value) {
                "(redacted)".to_owned()
            } else {
                value
            };
            format!(
                "{label} {path} = {}",
                shown.chars().take(60).collect::<String>()
            )
        })
        .collect()
}

fn leaf_values(value: &Value, path: &str, out: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                leaf_values(child, &format!("{path}.{key}"), out);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate().take(5) {
                leaf_values(child, &format!("{path}[{index}]"), out);
            }
        }
        Value::String(text) => out.push((path.to_owned(), text.clone())),
        other => out.push((path.to_owned(), other.to_string())),
    }
}

struct Detector {
    name: &'static str,
    pattern: Regex,
}

static DETECTORS: LazyLock<Vec<Detector>> = LazyLock::new(|| {
    let detector = |name, pattern: &str| Detector {
        name,
        pattern: Regex::new(pattern).expect("detector patterns are valid"),
    };
    vec![
        detector(
            "email",
            r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}",
        ),
        detector(
            "JWT",
            r"eyJ[A-Za-z0-9_-]{5,}\.eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{8,}",
        ),
        detector("bearer token", r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{12,}"),
        detector("AWS access key", r"\b(AKIA|ASIA)[0-9A-Z]{16}\b"),
        detector("private key", r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
        detector(
            "API token",
            r"\b(ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{36}\b|\bxox[abprs]-[A-Za-z0-9-]{10,}|\bsk_(live|test)_[A-Za-z0-9]{16,}",
        ),
        detector("URL password", r"[a-z][a-z0-9+.-]*://[^/\s:@]+:[^@\s/]+@"),
    ]
});

/// Domains reserved for examples and tests (RFC 2606, RFC 6761). An address
/// there cannot belong to a person.
const RESERVED_DOMAINS: &[&str] = &[
    ".test",
    ".example",
    ".invalid",
    ".localhost",
    "example.com",
    "example.net",
    "example.org",
];

/// Every string in the capture that looks secret, as `pointer: kind`.
pub fn scan(capture: &Capture) -> Vec<String> {
    let value = serde_json::to_value(capture).unwrap_or(Value::Null);
    let mut findings = Vec::new();
    scan_value(&value, "", &mut findings);
    findings
}

fn scan_value(value: &Value, pointer: &str, findings: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                scan_value(child, &format!("{pointer}/{key}"), findings);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                scan_value(child, &format!("{pointer}/{index}"), findings);
            }
        }
        Value::String(text) => {
            for detector in DETECTORS.iter() {
                let secret = detector
                    .pattern
                    .find_iter(text)
                    .any(|found| !allowed(detector.name, found.as_str()));
                if secret {
                    findings.push(format!("  {pointer}: {}", detector.name));
                }
            }
        }
        _ => {}
    }
}

fn allowed(kind: &str, found: &str) -> bool {
    let token = found.split_whitespace().last().unwrap_or(found);
    if is_masked(token) || found.contains("redacted-") {
        return true;
    }
    kind == "email"
        && RESERVED_DOMAINS
            .iter()
            .any(|domain| found.to_ascii_lowercase().ends_with(domain))
}

/// Whether a repository with `kept` checks may keep one more.
fn room_for_another(kept: usize) -> bool {
    kept < KEPT_CHECKS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kept_check_limit_holds_at_its_boundary() {
        assert_eq!(KEPT_CHECKS, 10_000);
        assert!(room_for_another(KEPT_CHECKS - 1));
        assert!(!room_for_another(KEPT_CHECKS));
        assert!(!room_for_another(KEPT_CHECKS + 1));
    }

    fn findings_in(text: &str) -> Vec<String> {
        let mut findings = Vec::new();
        scan_value(&Value::String(text.to_owned()), "", &mut findings);
        findings
    }

    #[test]
    fn secrets_are_found_and_masks_are_not() {
        assert_eq!(findings_in("write to alice@gmail.com").len(), 1);
        assert_eq!(
            findings_in("Bearer eyJhbGciOiJIUzI1.eyJzdWIiOiI3.c2lnbmF0dXJlLXZhbHVl").len(),
            2
        );
        let access_key = format!("{}{}", "AKIA", "ABCDEFGHIJKLMNOP");
        assert_eq!(findings_in(&access_key).len(), 1);
        assert_eq!(findings_in("postgres://todo:pw-1@db/todo").len(), 1);
        assert_eq!(
            findings_in("redacted-0123456789abcdef0123456789abcdef@redacted.invalid"),
            Vec::<String>::new()
        );
        assert_eq!(
            findings_in("Bearer redacted-0123456789abcdef0123456789abcdef"),
            Vec::<String>::new()
        );
        assert_eq!(findings_in("todo@example.test"), Vec::<String>::new());
        assert_eq!(
            findings_in("postgres://redacted-0123456789abcdef0123456789abcdef.invalid"),
            Vec::<String>::new()
        );
    }
}
