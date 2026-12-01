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

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::LazyLock;

use regex::Regex;
use reproit_engine::compare::{ReplayEnd, compare};
use reproit_engine::minimize::corpus_key;
use reproit_engine::redact::is_masked;
use reproit_record::limits::KEPT_CHECKS;
use reproit_record::{Body, Capture, Input, Label, Verdict};
use serde::Serialize;
use serde_json::Value;

use crate::app::{self, ReplayFlags, ReplayOptions};
use crate::commands::{minimize, print_json};
use crate::config::Project;
use crate::error::CliError;
use crate::sink::{self, Source};

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Capture IDs to keep.
    #[arg(required = true)]
    pub ids: Vec<String>,
    #[command(flatten)]
    pub replay: ReplayFlags,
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
    let options = args.replay.prepare(&project)?;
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
        print_json(&reports);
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
    let is_new = !matches!(source, Source::Kept(_));
    if is_new && let Some(twin) = corpus_twin(&sink::kept(project)?, &capture) {
        return Err(CliError::capture(&capture.id, covered(twin)));
    }
    let end = app::replay(project, &capture, options)?;
    let comparison = compare(&capture, &end, &project.config.compare.ignore);
    let prefix_before = capture.prefix.len();
    // A wanted request has only its status as expected. The kept check
    // compares the whole replayed outcome from now on.
    if capture.wanted
        && let ReplayEnd::Outcome { outcome, .. } = &end
    {
        (capture.expected, capture.wanted) = (outcome.clone(), false);
    }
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
        (_, verdict, _) => {
            let reason = format!("not kept: replay gives {verdict}: {}", comparison.detail);
            return Err(CliError::capture(&capture.id, reason));
        }
    };
    if shrink {
        capture = minimize::shrink(project, &capture, options, holds)?;
    }
    let findings = scan(&capture);
    if !findings.is_empty() {
        let reason = format!(
            "not kept: it holds data that looks secret. Add [redact] rules and record again:\n{}",
            findings.join("\n")
        );
        return Err(CliError::capture(&capture.id, reason));
    }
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
    let (before, after) = (report.prefix_before, report.prefix_after);
    if after != before {
        println!("  minimized prefix: {before} -> {after} operations");
    }
    println!("  stored fields (review before you commit):");
    for field in &report.fields {
        println!("    {field}");
    }
}

fn stored_fields(capture: &Capture) -> Vec<String> {
    let mut fields = Vec::new();
    for operation in capture.prefix.iter().chain([&capture.target]) {
        if let Input::Http {
            method,
            path,
            headers,
            body,
        } = &operation.input
        {
            let names: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
            let id = &operation.id;
            fields.push(format!(
                "{id} {method} {path} headers: {}",
                names.join(", ")
            ));
            fields.extend(body_fields(&format!("{id} request"), body));
        }
    }
    fields.extend(body_fields("expected response", &capture.expected.body));
    fields
}

fn body_fields(label: &str, body: &Body) -> Vec<String> {
    let Body::Json { value } = body else {
        return Vec::new();
    };
    let mut fields = Vec::new();
    walk(value, "$", JSON_PATH, &mut |path, leaf| {
        let text = leaf.as_str().map_or(leaf.to_string(), str::to_owned);
        let shown = if is_masked(&text) {
            "(redacted)"
        } else {
            &text
        };
        let shown: String = shown.chars().take(60).collect();
        fields.push(format!("{label} {path} = {shown}"));
    });
    fields
}

/// How `walk` writes paths: the key separator, the index brackets, and the
/// array items it visits.
type PathStyle = (&'static str, &'static str, &'static str, usize);
/// `$.a[0]`, with the first five items of an array, for review.
const JSON_PATH: PathStyle = (".", "[", "]", 5);
/// `/a/0`, with every item, for the secret scan.
const JSON_POINTER: PathStyle = ("/", "/", "", usize::MAX);

/// Calls `visit` with each leaf of `value` and its path.
fn walk(value: &Value, path: &str, style: PathStyle, visit: &mut dyn FnMut(&str, &Value)) {
    let (dot, open, close, max_items) = style;
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                walk(child, &format!("{path}{dot}{key}"), style, visit);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate().take(max_items) {
                walk(child, &format!("{path}{open}{index}{close}"), style, visit);
            }
        }
        leaf => visit(path, leaf),
    }
}

static DETECTORS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    [
        ("email", r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}"),
        ("JWT", r"eyJ[A-Za-z0-9_-]{5,}\.eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{8,}"),
        ("bearer token", r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{12,}"),
        ("AWS access key", r"\b(AKIA|ASIA)[0-9A-Z]{16}\b"),
        ("private key", r"-----BEGIN [A-Z ]*PRIVATE KEY-----"),
        (
            "API token",
            r"\b(ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{36}\b|\bxox[abprs]-[A-Za-z0-9-]{10,}|\bsk_(live|test)_[A-Za-z0-9]{16,}",
        ),
        ("URL password", r"[a-z][a-z0-9+.-]*://[^/\s:@]+:[^@\s/]+@"),
    ]
    .into_iter()
    .map(|(name, pattern)| (name, Regex::new(pattern).expect("detector patterns are valid")))
    .collect()
});

/// Domains reserved for examples and tests (RFC 2606, RFC 6761). An address
/// there cannot belong to a person.
const RESERVED_DOMAINS: [&str; 7] = [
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
    walk(value, pointer, JSON_POINTER, &mut |pointer, leaf| {
        let Some(text) = leaf.as_str() else { return };
        for (name, pattern) in DETECTORS.iter() {
            if pattern
                .find_iter(text)
                .any(|found| !allowed(name, found.as_str()))
            {
                findings.push(format!("  {pointer}: {name}"));
            }
        }
    });
}

fn allowed(kind: &str, found: &str) -> bool {
    let token = found.split_whitespace().last().unwrap_or(found);
    if is_masked(token) || found.contains("redacted-") {
        return true;
    }
    let lower = found.to_ascii_lowercase();
    kind == "email"
        && RESERVED_DOMAINS
            .iter()
            .any(|domain| lower.ends_with(domain))
}

/// The kept success with the same corpus key (route, status, and effect kinds)
/// as a new success capture. "Minimize" keeps one success per signature.
fn corpus_twin<'a>(kept: &'a [(PathBuf, Capture)], capture: &Capture) -> Option<&'a Capture> {
    let key = (capture.label == Label::Success).then(|| corpus_key(capture))?;
    kept.iter().map(|(_, other)| other).find(|other| {
        other.label == Label::Success && other.id != capture.id && corpus_key(other) == key
    })
}

/// Why a success is not kept, in words for a new user: the corpus key is the
/// route, the status, and the kinds of calls.
fn covered(twin: &Capture) -> String {
    let (id, target) = (&twin.id, &twin.target);
    format!(
        "not kept: kept check {id} already covers {} with status {} and the same kinds of \
         calls. Run reproit check {id}",
        target.name, target.outcome.status
    )
}

fn room_for_another(kept: usize) -> bool {
    kept < KEPT_CHECKS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_success_corpus_keeps_one_capture_per_signature() {
        let load =
            |json: &str| -> Capture { reproit_record::decode_capture(json.as_bytes()).unwrap() };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/todo-axum/reproit/kept");
        let mut kept: Vec<(PathBuf, Capture)> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), load(&std::fs::read_to_string(path).unwrap())))
            .collect();
        kept.sort_by(|a, b| a.1.id.cmp(&b.1.id));
        let success = kept
            .iter()
            .find(|(_, c)| c.label == Label::Success)
            .unwrap()
            .1
            .clone();
        // The same capture kept again is not a twin of itself.
        assert!(corpus_twin(&kept, &success).is_none());
        // Another success with the same signature is.
        let mut copy = success.clone();
        copy.id = reproit_record::CaptureId::try_from("s-copy".to_owned()).unwrap();
        let twin = corpus_twin(&kept, &copy).unwrap();
        assert_eq!(twin.id, success.id);
        let (id, route) = (&success.id, &success.target.name);
        let status = success.target.outcome.status;
        assert_eq!(
            covered(twin),
            format!(
                "not kept: kept check {id} already covers {route} with status {status} and the \
                 same kinds of calls. Run reproit check {id}"
            )
        );
        // A different status is a different signature, and failures are never twins.
        copy.target.outcome.status = 299;
        assert!(corpus_twin(&kept, &copy).is_none());
        let failure = kept
            .iter()
            .find(|(_, c)| c.label == Label::Failure)
            .unwrap()
            .1
            .clone();
        let mut failure_copy = failure.clone();
        failure_copy.id = reproit_record::CaptureId::try_from("f-copy".to_owned()).unwrap();
        assert!(corpus_twin(&kept, &failure_copy).is_none());
    }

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
