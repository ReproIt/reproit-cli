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
//! emails, tokens, and keys, and for an unmasked value under a secret name (a
//! JSON key, header, or query parameter). It refuses a match and prints the
//! stored fields. An email at a reserved example domain is test data.
//!
//! `port` writes through the same two steps: `expect` sets the verdict that
//! the check holds and its masked expected outcome, and `finish` gives fresh
//! random values, shrinks for keep only, and writes through the scan.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::LazyLock;

use regex::Regex;
use reproit_engine::buffer;
use reproit_engine::compare::{self, ReplayEnd};
use reproit_engine::minimize::corpus_key;
use reproit_engine::redact::pii::{self, RESERVED_DOMAINS};
use reproit_engine::redact::{is_masked, random_forms};
use reproit_record::effect::{is_secret_header, is_secret_name};
use reproit_record::limits::{KEPT_CHECKS, MINIMIZER_REPLAYS};
use reproit_record::{Body, Capture, Input, Label, Outcome, Verdict};
use serde::Serialize;
use serde_json::Value;

use crate::answer::{self, Stop};
use crate::app::{self, Replay, ReplayFlags};
use crate::commands::{check, fresh, minimize, print};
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
    /// The answered calls of the kept check.
    pub answered: Vec<String>,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let replay = args.replay.prepare(&project)?;
    // Text shows each report as soon as it is ready, JSON all at the end.
    let show: fn(&KeepReport) = if json { |_| {} } else { print_report };
    let mut reports = Vec::new();
    for id in &args.ids {
        reports.push(keep_one(&replay, id, !args.no_minimize).inspect(show)?);
    }
    Ok(print(json, &reports, |_| {}))
}

pub fn keep_one(replay: &Replay, id: &str, shrink: bool) -> Result<KeepReport, CliError> {
    let project = replay.project;
    let (mut capture, source) = sink::load(project, id)?;
    let is_new = !matches!(source, Source::Kept(_));
    if is_new && let Some(twin) = corpus_twin(&sink::kept(project)?, &capture) {
        return Err(CliError::capture(&capture.id, covered(twin)));
    }
    let decided = check::decide(replay, &capture, false)?;
    let prefix_before = capture.prefix.len();
    let port = answer::port_command(capture.id.as_str(), replay.sandbox);
    let holds = expect(&mut capture, &decided, "kept", &port)?;
    let shrink = if shrink { Shrink::Yes } else { Shrink::No };
    let (_, comparison, seeded) = decided;
    let (capture, path) = finish(replay, &capture, holds, seeded, shrink, is_new)?;
    Ok(KeepReport {
        id: capture.id.to_string(),
        verdict: comparison.verdict,
        path: path.display().to_string(),
        fields: stored_fields(&capture),
        prefix_before,
        prefix_after: capture.prefix.len(),
        answered: answer::answered(&capture),
    })
}

/// Whether `finish` shrinks the check before it writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shrink {
    Yes,
    No,
}

/// The verdict that the kept check must hold from now on, for `keep` and
/// `port`. A `changed` success or a `fixed` failure stores the replayed
/// outcome as expected, masked as record masks it, so it holds `same` or
/// `fixed`. Any other verdict that does not hold as it is gets a refusal
/// that starts `not <verb>` and, at an unrecorded call, names the `port`
/// command that answers it.
pub fn expect(
    capture: &mut Capture,
    decided: &check::Decided,
    verb: &str,
    port: &str,
) -> Result<Verdict, CliError> {
    let (end, comparison, _) = decided;
    let end = end.clone().unwrap_or(ReplayEnd::Crashed(String::new()));
    // A wanted request has only its status as expected. The kept check
    // compares the whole replayed outcome from now on.
    if capture.wanted
        && let ReplayEnd::Outcome { outcome, .. } = &end
    {
        capture.wanted = false;
        set_expected(capture, outcome);
    }
    match (capture.label, comparison.verdict, &end) {
        (Label::Success, Verdict::Same, _) => Ok(Verdict::Same),
        (Label::Failure, Verdict::StillFails, _) => Ok(Verdict::StillFails),
        (label, Verdict::Changed | Verdict::Fixed, ReplayEnd::Outcome { outcome, .. }) => {
            set_expected(capture, outcome);
            Ok(match label {
                Label::Failure => Verdict::Fixed,
                Label::Success => Verdict::Same,
            })
        }
        (_, verdict, end) => {
            let stop = Stop::of(Some(end), verdict, capture, port);
            let stop = Stop::after(stop.as_ref());
            let detail = &comparison.detail;
            let reason = format!("not {verb}: replay gives {verdict}: {detail}{stop}");
            Err(CliError::capture(&capture.id, reason))
        }
    }
}

/// The one way a check reaches `reproit/kept/`, for `keep` and `port`. It
/// gives each recorded random value fresh bytes (decision 167), shrinks
/// when asked, holds the limit of kept checks, and writes through the scan.
/// `capture` must already hold its expected outcome from `expect`.
pub fn finish(
    replay: &Replay,
    capture: &Capture,
    holds: Verdict,
    seeded: bool,
    shrink: Shrink,
    is_new: bool,
) -> Result<(Capture, PathBuf), CliError> {
    let mut budget = MINIMIZER_REPLAYS;
    // Fresh values first, while the capture still has the operation that
    // drew each one: shrinking can drop a login whose session ID a later
    // operation still holds.
    let draws = fresh::draws(capture, app::fill_random)?;
    // A strict check must stay strict: seeded replay proves less.
    let mut verdict_of = |c: &Capture| {
        let compared = if seeded {
            check::decide(replay, c, true).map(|decided| decided.1)
        } else {
            replay.run(c, None).map(|ran| ran.1)
        };
        compared.map(|comparison| comparison.verdict)
    };
    let mut capture = fresh::fresh(capture, &draws, holds, &mut budget, &mut verdict_of)?;
    // The minimizer replays strictly, so it cannot shrink a seeded check.
    if shrink == Shrink::Yes && !seeded {
        let smaller = minimize::shrink(replay, &capture, holds, &mut budget)?;
        let masked = fresh::mask_orphans(&smaller, &capture)?;
        capture = match verdict_of(&masked)? {
            verdict if verdict == holds => masked,
            _ => smaller,
        };
    }
    if is_new && !room_for_another(sink::kept(replay.project)?.len()) {
        return Err(CliError::Usage(format!(
            "this repository already has {KEPT_CHECKS} kept checks: remove some first"
        )));
    }
    let path = write(replay.project, &capture)?;
    Ok((capture, path))
}

/// Stores the replayed `outcome` as the expected one, masked as record
/// masks it. The replayed app can make a value that record masks (a time
/// that passes the Luhn check, decision 179), and a kept check is committed.
/// The masks come from the redactor that compare uses: with the key that
/// made the capture's masks, they are the masks record makes, and later
/// replay compares them exactly. Without that key (CI with no
/// `REPROIT_REDACT_KEY`), a new mask is from a key of this process only, so
/// the capture no longer names a key, and each mask matches any value that
/// redaction masks (decision 158).
fn set_expected(capture: &mut Capture, outcome: &Outcome) {
    let same_key = compare::masker(capture).is_some();
    let redactor = buffer::rules_redactor();
    let (masked, subjects) = redactor.redact_outcome(outcome.clone(), random_forms(capture));
    let new_masks = masked.headers != outcome.headers || masked.body != outcome.body;
    if same_key {
        let all: BTreeSet<String> = capture.subjects.iter().cloned().chain(subjects).collect();
        capture.subjects = all.into_iter().collect();
    } else if new_masks {
        capture.mask_key = None;
    }
    capture.expected = masked;
}

fn print_report(report: &KeepReport) {
    let verdict = answer::verdict_text(report.verdict, false, &report.answered);
    println!("kept {}: {verdict} -> {}", report.id, report.path);
    let (before, after) = (report.prefix_before, report.prefix_after);
    if after != before {
        println!("  minimized prefix: {before} -> {after} operations");
    }
    print_fields(&report.fields);
}

/// The review list of a kept check. The scan cannot find a value with no
/// shape (a name or an address), so a person reads the list before a
/// commit. `port` prints it too.
pub fn print_fields(fields: &[String]) {
    println!("  stored fields (review before you commit):");
    for field in fields {
        println!("    {field}");
    }
}

pub fn stored_fields(capture: &Capture) -> Vec<String> {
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
            let (id, names) = (&operation.id, names.join(", "));
            fields.push(format!("{id} {method} {path} headers: {names}"));
            fields.extend(body_fields(&format!("{id} request"), body));
        }
    }
    fields.extend(body_fields("expected response", &capture.expected.body));
    fields
}

fn body_fields(label: &str, body: &Body) -> Vec<String> {
    let mut fields = Vec::new();
    if let Body::Json { value } = body {
        walk(value, "$", JSON_PATH, &mut |path, leaf| {
            let shown = shown(leaf);
            fields.push(format!("{label} {path} = {shown}"));
        });
    }
    fields
}

/// One value of the review list, whole. A cut at 60 characters hid a card
/// number at the end of a free-text field (trial 13), and a reviewer reads
/// the list for what the scan cannot find. A string is quoted and escaped,
/// so a newline, a control character, or a direction mark cannot hide text
/// or make a false line. The capture bounds the line: `decode_capture`
/// refuses a request body above 256 KiB and a capture above 8 MiB.
fn shown(leaf: &Value) -> String {
    match leaf.as_str() {
        Some(text) if is_masked(text) => "(redacted)".to_owned(),
        Some(text) => format!("{text:?}"),
        None => leaf.to_string(),
    }
}

/// How `walk` writes paths: the key separator, the index brackets, and the
/// array items it visits.
type PathStyle = (&'static str, &'static str, &'static str, usize);
/// `$.a[0]`, with the first five items of an array, for review.
const JSON_PATH: PathStyle = (".", "[", "]", 5);
/// `/a/0`, with every item, for the secret scan.
const JSON_POINTER: PathStyle = ("/", "/", "", usize::MAX);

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

/// Writes a kept check. Kept checks are committed to git, so a capture that
/// holds data that looks secret is refused. Only `finish` calls it: the scan
/// lets a random value pass under a secret name because `finish` gave it
/// fresh bytes first.
fn write(project: &Project, capture: &Capture) -> Result<PathBuf, CliError> {
    let findings = findings(capture)?;
    if findings.is_empty() {
        return sink::write_kept(project, capture);
    }
    let reason = format!(
        "not kept: it holds data that looks secret. Add [redact] rules and record again:\n{}",
        findings.join("\n")
    );
    Err(CliError::capture(&capture.id, reason))
}

/// The data in `capture` that looks secret, as `pointer: kind`: the one
/// scan of `keep` and `port`.
fn findings(capture: &Capture) -> Result<Vec<String>, CliError> {
    // A capture that cannot be read is not kept: the scan must see it all.
    let value = serde_json::to_value(capture).map_err(|error| {
        CliError::capture(
            &capture.id,
            format!("not kept: the scan cannot read it: {error}"),
        )
    })?;
    Ok(scan_with(&app_data(value), &random_forms(capture)))
}

/// The capture as JSON without the fields that the recorder writes: IDs,
/// times, call keys, subject hashes, and the results of clock and random
/// calls. Redaction never reads them, and a time or an ID of 13 to 19
/// digits passes the Luhn check of a card number 1 time in 10. The
/// pointers of the other fields do not change.
fn app_data(mut capture: Value) -> Value {
    let strip = |value: &mut Value, keys: &[&str]| {
        if let Value::Object(map) = value {
            for key in keys {
                map.remove(*key);
            }
        }
    };
    strip(
        &mut capture,
        &["id", "captured_at_ms", "subjects", "mask_key", "crash"],
    );
    if let Some(ported) = capture.get_mut("ported") {
        strip(ported, &["from"]);
    }
    let Value::Object(map) = &mut capture else {
        return capture;
    };
    let mut operations: Vec<&mut Value> = Vec::new();
    for (key, value) in map.iter_mut() {
        match (key.as_str(), value) {
            ("startup" | "target", operation) => operations.push(operation),
            ("prefix" | "children", Value::Array(items)) => operations.extend(items.iter_mut()),
            _ => {}
        }
    }
    for operation in operations {
        strip(operation, &["id", "parent", "span"]);
        let Some(Value::Array(effects)) = operation.get_mut("effects") else {
            continue;
        };
        for effect in effects {
            strip(effect, &["seq", "call_key", "at_us"]);
            if matches!(effect["kind"].as_str(), Some("clock" | "random")) {
                strip(effect, &["result"]);
            }
        }
    }
    capture
}

/// Every string in `value` that looks secret, as `pointer: kind`.
#[cfg(test)]
fn scan(value: &Value) -> Vec<String> {
    scan_with(value, &BTreeSet::new())
}

/// As `scan`, but a value in `random` passes under a secret name: it is a
/// fresh random value that `keep` made (a session ID).
fn scan_with(value: &Value, random: &BTreeSet<String>) -> Vec<String> {
    let mut findings = Vec::new();
    walk(value, "", JSON_POINTER, &mut |pointer, leaf| {
        // A card number can also be a JSON number, as an integer or an f64.
        if let Value::Number(number) = leaf
            && pii::card_number(number).is_some()
        {
            findings.push(format!("  {pointer}: card number"));
        }
        let Some(text) = leaf.as_str() else { return };
        if pii::find(text).iter().any(|f| f.kind == pii::Kind::Card) {
            findings.push(format!("  {pointer}: card number"));
        }
        for (name, pattern) in DETECTORS.iter() {
            if pattern.find_iter(text).any(|m| !allowed(name, m.as_str())) {
                findings.push(format!("  {pointer}: {name}"));
            }
        }
        if let Some(name) = unmasked_name(value, pointer, text).filter(|_| !random.contains(text)) {
            findings.push(format!("  {pointer}: a value under the secret name {name}"));
        }
    });
    findings
}

/// The secret name of `text` at `pointer` when `text` is not masked: a query
/// parameter in it, its header name, or a JSON key above it.
fn unmasked_name<'a>(root: &'a Value, pointer: &'a str, text: &'a str) -> Option<&'a str> {
    let unmasked =
        |value: &str| !value.is_empty() && !value.contains("redacted-") && !is_masked(value);
    let pairs = text
        .split_once('?')
        .map_or("", |(_, query)| query)
        .split('&');
    let query = pairs.filter_map(|pair| pair.split_once('='));
    if let Some((name, _)) = query
        .into_iter()
        .find(|(n, v)| is_secret_name(n) && unmasked(v))
    {
        return Some(name);
    }
    // A header is a `[name, value]` pair.
    let pair = pointer
        .strip_suffix("/1")
        .and_then(|p| root.pointer(&format!("{p}/0")));
    let header = pair
        .and_then(Value::as_str)
        .filter(|name| is_secret_header(name));
    let key = || pointer.split('/').find(|key| is_secret_name(key));
    header.or_else(key).filter(|_| unmasked(text))
}

fn allowed(kind: &str, found: &str) -> bool {
    let token = found.split_whitespace().last().unwrap_or(found);
    let domain = found
        .rsplit_once('@')
        .map(|(_, d)| format!(".{}", d.to_ascii_lowercase()));
    let reserved = kind == "email"
        && domain.is_some_and(|d| RESERVED_DOMAINS.iter().any(|end| d.ends_with(end)));
    is_masked(token) || found.contains("redacted-") || reserved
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
    let (id, name, status) = (&twin.id, &twin.target.name, twin.target.outcome.status);
    format!(
        "not kept: kept check {id} already covers {name} with status {status} and the same \
         kinds of calls. Run reproit check {id}"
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

    /// Regression: keep of a `fixed` failure or a `changed` success stored
    /// the raw replayed outcome, and a time that passes the Luhn check made
    /// keep refuse it as a card number. Without the key that made the
    /// capture's masks, the new mask is from this process only, so the
    /// capture stops naming the key.
    #[test]
    fn a_new_expected_outcome_is_masked_before_the_scan() {
        const STAMP: u64 = 1_796_315_793_713;
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/todo-axum/reproit/kept");
        let path = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        let text = std::fs::read_to_string(path.path()).unwrap();
        let mut capture = reproit_record::decode_capture(text.as_bytes()).unwrap();
        let other_key = Some("0123456789abcdef".to_owned());
        let body = |value: Value| Body::Json { value };
        let plain = Outcome::new(200, vec![], body(serde_json::json!({"n": 1})), None);
        capture.mask_key = other_key.clone();
        set_expected(&mut capture, &plain);
        assert_eq!(capture.mask_key, other_key, "no new mask, so the key stays");
        assert_eq!(capture.expected.body, plain.body);
        let stamped = serde_json::json!({"at": STAMP, "text": STAMP.to_string(), "n": 1});
        let replayed = Outcome::new(200, vec![], body(stamped), None);
        set_expected(&mut capture, &replayed);
        assert_eq!(capture.mask_key, None);
        let Body::Json { value } = &capture.expected.body else {
            panic!("{:?}", capture.expected.body);
        };
        assert!(is_masked(value["at"].as_str().unwrap()), "{value}");
        assert!(is_masked(value["text"].as_str().unwrap()), "{value}");
        assert_eq!(findings(&capture).unwrap(), Vec::<String>::new());
        // The next check: the same time is the same, a real change is found.
        let masker = compare::masker(&capture);
        let difference = |now: &Outcome| {
            reproit_engine::compare::difference(&capture.expected, now, &[], masker)
        };
        assert_eq!(difference(&replayed), None);
        let changed = serde_json::json!({"at": STAMP, "text": STAMP.to_string(), "n": 2});
        let changed = Outcome::new(200, vec![], body(changed), None);
        assert_eq!(difference(&changed).unwrap(), "$.n: 1 became 2");
    }

    /// Regression (trial 13, blocker 2): the review list cut the free-text
    /// `gift_message` at 60 characters, before the card number at its end.
    /// The trial's slash form is not a card under decision 179, so neither
    /// redaction nor the scan finds it, and only the list shows it.
    #[test]
    fn the_review_list_shows_each_whole_value() {
        let card = "4111/1111/1111/1111";
        let message =
            format!("Happy birthday Dana! Enjoy the trip to Lisbon. Card exp 12/29: {card}");
        assert!(
            message.find(card) > Some(60),
            "the trial's cut must hide the card"
        );
        let mask = "redacted-0123456789abcdef0123456789abcdef";
        let tricks = "line one\nline two \u{202e}evil";
        let body = Body::Json {
            value: serde_json::json!({"gift_message": message, "email": mask,
                "qty": 2, "tricks": tricks}),
        };
        let fields = body_fields("expected response", &body);
        assert_eq!(
            scan(&serde_json::json!({ "m": message })),
            Vec::<String>::new()
        );
        let shown = |path: &str| {
            let prefix = format!("expected response $.{path} = ");
            let line = fields.iter().find_map(|f| f.strip_prefix(&prefix));
            line.unwrap_or_else(|| panic!("{path}: {fields:?}"))
                .to_owned()
        };
        assert_eq!(shown("gift_message"), format!("{message:?}"));
        assert!(shown("gift_message").contains(card));
        assert_eq!(shown("email"), "(redacted)");
        assert_eq!(shown("qty"), "2");
        // A newline or a direction mark cannot make a false line or hide text.
        assert_eq!(shown("tricks"), r#""line one\nline two \u{202e}evil""#);
        assert!(fields.iter().all(|f| !f.contains('\n')), "{fields:?}");
    }

    fn findings_in(text: &str) -> Vec<String> {
        scan(&Value::String(text.to_owned()))
    }

    /// Regression (trial 10): keep wrote `$.card.pan = 5555555555554444` to a
    /// kept check and only listed it for review.
    #[test]
    fn a_card_number_is_refused_as_text_and_as_a_number() {
        assert_eq!(findings_in("5555555555554444"), ["  : card number"]);
        assert_eq!(findings_in("pay 4111 1111 1111 1111"), ["  : card number"]);
        let number = serde_json::json!({"pan": 5_555_555_555_554_444_u64});
        assert_eq!(scan(&number), ["  /pan: card number"]);
        assert_eq!(findings_in("order 1796286916351234"), Vec::<String>::new());
    }

    /// Regression (trial 11): keep accepted a dotted card, a Maestro card,
    /// and the brands that the detector did not know. Now (decision 179) a
    /// card is any run of 13 to 19 digits that passes the Luhn check.
    #[test]
    fn every_card_form_is_refused() {
        let card = ["  : card number"];
        for text in [
            "4111.1111.1111.1111",
            "6759649826438453",
            "6759649826438453003",
            "4111 1111-1111.1111",
            "5018123456789014",
            "8170123456789012",
            "6500021234567890127",
            // No brand has these prefixes. An ID that passes the Luhn check
            // is refused: the owner chose this false positive.
            "7012345678901232",
            "9012345678901238",
        ] {
            assert_eq!(findings_in(text), card, "{text}");
        }
        let numbers = serde_json::json!({"a": 4_111_111_111_111_111_u64,
            "b": 4_111_111_111_111_111.0_f64, "c": 6_759_649_826_438_453_u64,
            "d": 6_759_649_826_438_453_003_u64, "e": 7_012_345_678_901_232_u64});
        assert_eq!(
            scan(&numbers),
            ["a", "b", "c", "d", "e"].map(|key| format!("  /{key}: card number"))
        );
        for text in [
            "4111.11",
            "4.1.1.1",
            "203.0.113.45",
            "1796286916351234",
            "6759649826438454",
            // A Luhn-valid run of 12 digits and one of 20.
            "411111111117",
            "12345678901234567894",
        ] {
            assert_eq!(findings_in(text), Vec::<String>::new(), "{text}");
        }
        let numbers = serde_json::json!({"price": 4111.11, "at_us": 1_796_286_916_351_234_u64,
            "short": 411_111_111_117_u64, "neg": -4_111_111_111_111_111_i64});
        assert_eq!(scan(&numbers), Vec::<String>::new());
    }

    /// The fields that the recorder writes are not app data, and a time or
    /// an ID of 13 to 19 digits passes the Luhn check 1 time in 10. Keep
    /// and port must not refuse a capture for them.
    #[test]
    fn times_and_ids_of_the_recorder_are_not_scanned() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/todo-axum/reproit/kept");
        let path = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        let text = std::fs::read_to_string(path.path()).unwrap();
        let mut capture = reproit_record::decode_capture(text.as_bytes()).unwrap();
        // Each one passes the Luhn check.
        capture.captured_at_ms = 1_796_303_025_102;
        capture.target.span = Some(reproit_record::Span {
            start_us: 9_999_999_999_999_995,
            end_us: 1_234_567_890_128,
        });
        let clock = reproit_record::Effect::new(
            0,
            reproit_record::Call::Clock {
                source: "wall".into(),
            },
            serde_json::json!({"ok": 1_234_567_890_128_u64}),
        );
        capture.target.effects.push(clock);
        for effect in &mut capture.target.effects {
            effect.at_us = Some(9_999_999_999_999_995);
        }
        let value = serde_json::to_value(&capture).unwrap();
        assert_ne!(scan(&value), Vec::<String>::new());
        assert_eq!(scan(&app_data(value)), Vec::<String>::new());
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

    /// The README calls these domains test data: an address there is kept,
    /// and a domain that only ends with the same letters is not.
    #[test]
    fn example_domains_are_test_data() {
        for email in [
            "probe.person@corp.example",
            "a@b.test",
            "a@x.invalid",
            "a@localhost.localhost",
            "a@example.com",
            "a@mail.example.org",
            "a@EXAMPLE.NET",
        ] {
            assert_eq!(findings_in(email), Vec::<String>::new(), "{email}");
        }
        for email in ["a@notexample.com", "a@example.com.evil.io", "a@testing.io"] {
            assert_eq!(findings_in(email).len(), 1, "{email}");
        }
    }

    /// Regression (step 13 adoption trial): keep wrote a check with
    /// `qs_SECRET_token_abc123`, `hdr_SECRET_xaccess_999`, `sess_SECRET_777`,
    /// and a raw `password_hash`, which have no email, token, or key shape.
    #[test]
    fn unmasked_values_under_secret_names_are_refused() {
        let mask = "redacted-0123456789abcdef0123456789abcdef";
        let capture = |query: &str, header: &str, session: &str, hash: &str| {
            serde_json::json!({"input": {"path": format!("/me?page=2&access_token={query}"),
                "headers": [["x-access-token", header], ["X-Session-Id", session],
                    ["accept", "*/*"]]},
                "rows": [{"id": 1, "password_hash": hash, "token_count": 3}]})
        };
        let raw = capture(
            "qs_SECRET_token_abc123",
            "hdr_SECRET_xaccess_999",
            "sess_SECRET_777",
            "$2b$10$abc",
        );
        let findings = scan(&raw);
        assert_eq!(findings.len(), 4, "{findings:?}");
        for name in [
            "access_token",
            "x-access-token",
            "X-Session-Id",
            "password_hash",
        ] {
            assert!(
                findings.iter().any(|f| f.ends_with(name)),
                "{name}: {findings:?}"
            );
        }
        assert_eq!(scan(&capture(mask, mask, mask, mask)), Vec::<String>::new());
        // Regression: a password hash keeps its shape when masked (hash-masks), and
        // keep refused the masked hash of the acceptance run.
        let hasher =
            reproit_engine::redact::Redactor::new(reproit_record::config::Redact::default());
        let hash = "$argon2id$v=19$m=65536,t=3,p=4$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";
        let masked = hasher.mask(hash);
        assert!(is_masked(&masked), "{masked}");
        assert_eq!(
            scan(&capture(mask, mask, mask, &masked)),
            Vec::<String>::new()
        );
    }

    /// The committed example checks pass the scan.
    #[test]
    fn the_example_checks_hold_no_secret() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        for app in ["todo-axum", "todo-express"] {
            for entry in std::fs::read_dir(root.join(app).join("reproit/kept")).unwrap() {
                let bytes = std::fs::read(entry.unwrap().path()).unwrap();
                let kept = reproit_record::decode_capture(&bytes).unwrap();
                assert_eq!(findings(&kept).unwrap(), Vec::<String>::new());
            }
        }
    }
}
