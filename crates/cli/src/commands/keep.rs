//! `reproit keep`: replays a capture and writes it to `reproit/kept/`. A
//! `same` success and a `still_fails` failure (shrunk) are kept as they are. A
//! `changed` success or a `fixed` failure is kept with the new outcome as
//! expected. Kept checks are committed to git, so each one goes through the
//! rules of redaction, fresh random values, and a scan for secrets first.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::LazyLock;

use regex::Regex;
use reproit_engine::buffer;
use reproit_engine::compare::{self, ReplayEnd};
use reproit_engine::minimize::corpus_key;
use reproit_engine::redact::pii;
use reproit_engine::redact::random_forms;
use reproit_engine::redact::{Redactor, holds_card, is_masked, is_secret, pairs_hold_card};
use reproit_record::effect::{CardField, card_field, is_secret_header};
use reproit_record::limits::{KEPT_CHECKS, MINIMIZER_REPLAYS};
use reproit_record::{Capture, Expect, Label, Outcome, Verdict};
use serde::Serialize;
use serde_json::Value;

use crate::answer::{self, Stop};
use crate::app::{self, Replay, ReplayFlags};
use crate::commands::port::{self, Edits};
use crate::commands::{check, fresh, minimize, print, review};
use crate::config::Project;
use crate::error::CliError;
use crate::proof;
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
    /// Keep a `different_failure` as the expected outcome, for a fix that
    /// answers with a deliberate error such as a 503. Replay of the same
    /// capture on the code with the bug must have given `still_fails`.
    #[arg(long)]
    pub expect_failure: bool,
    /// The status that replay must give, when the recorded outcome is a bug
    /// that was not a failure, such as a wrong 404. The check fails until a
    /// fix gives the status (decision 281).
    #[arg(long, value_name = "STATUS")]
    pub expect: Option<u16>,
    #[command(flatten)]
    pub edits: Edits,
}

#[derive(Debug, Serialize)]
pub struct KeepReport {
    pub id: String,
    pub verdict: Verdict,
    pub seeded: bool,
    pub path: String,
    pub fields: Vec<String>,
    pub prefix_before: usize,
    pub prefix_after: usize,
    pub answered: Vec<String>,
    pub expected: Option<String>,
}

/// What the user stated that the kept check must give: `--expect`, or a
/// failure that `--expect-failure` pins as `Kept` (decision 281).
pub fn stated(status: Option<u16>, failure: bool) -> Result<Expect, CliError> {
    Ok(match (status, failure) {
        (Some(status @ 100..=599), false) => Expect::Status { status },
        (None, true) => Expect::Kept,
        (None, false) => Expect::Recorded,
        _ => return Err(CliError::Usage(EXPECT_RULE.into())),
    })
}

const EXPECT_RULE: &str =
    "--expect takes one status from 100 to 599, and not with --expect-failure";

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let replay = args.replay.prepare(&project)?;
    let stated = stated(args.expect, args.expect_failure)?;
    if args.edits.any() {
        let [id] = args.ids.as_slice() else {
            let usage = "--route, --set, and --answer port one capture ID";
            return Err(CliError::Usage(usage.into()));
        };
        let report = port::port_one(&replay, id, &args.edits, &args.replay, stated)?;
        return Ok(print(json, &report, port::print_report));
    }
    // Text shows each report as soon as it is ready, JSON all at the end.
    let show: fn(&KeepReport) = if json { |_| {} } else { print_report };
    let shrink = if args.no_minimize {
        Shrink::No
    } else {
        Shrink::Yes
    };
    let keep = |id: &String| keep_one(&replay, id, shrink, stated).inspect(show);
    let reports = args.ids.iter().map(keep).collect::<Result<Vec<_>, _>>()?;
    Ok(print(json, &reports, |_| {}))
}

pub fn keep_one(
    replay: &Replay,
    id: &str,
    shrink: Shrink,
    stated: Expect,
) -> Result<KeepReport, CliError> {
    let (mut capture, source) = sink::load(replay.project, id)?;
    state(&mut capture, stated);
    let is_new = !matches!(source, Source::Kept(_));
    if is_new && let Some(twin) = corpus_twin(&sink::kept(replay.project)?.0, &capture) {
        return Err(CliError::capture(&capture.id, covered(twin)));
    }
    let decided = check::decide(replay, &capture, false)?;
    let decided = proof::proven(replay.project, &capture, !is_new, decided)?;
    let prefix_before = capture.prefix.len();
    let command = answer::command("keep", capture.id.as_str(), replay.sandbox);
    let verb = ("kept", command.as_str());
    let holds = expect(replay.project, &mut capture, &decided, verb, stated)?;
    let (capture, path) = finish(replay, &capture, holds, decided.2, shrink, is_new)?;
    Ok(KeepReport {
        id: capture.id.to_string(),
        verdict: if stated == Expect::Recorded {
            decided.1.verdict
        } else {
            holds
        },
        seeded: decided.2,
        path: path.display().to_string(),
        fields: review::stored_fields(&capture),
        prefix_before,
        prefix_after: capture.prefix.len(),
        answered: answer::answered(&capture),
        expected: compare::stated(&capture),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shrink {
    Yes,
    No,
}

/// How `--expect-failure` refuses (decision 269).
const PIN_RULE: &str = ". --expect-failure keeps only a different_failure response, and only \
    after a replay of this capture on the code with the bug gave still_fails: run `reproit fix` \
    with this ID on that code first";

/// A status that the user stated holds before replay, so replay of the code
/// with the bug gives `still_fails`. A pinned failure needs the replay first.
pub fn state(capture: &mut Capture, stated: Expect) {
    if let Expect::Status { .. } = stated {
        capture.expect = stated;
    }
}

/// The verdict that the kept check holds from now on. A `changed` success
/// stores the replayed outcome as expected. A check with a bug stores the
/// outcome of a `fixed`, or with `--expect-failure` a proven
/// `different_failure` response, as `Kept` and holds it as `fixed`
/// (decision 281). Any other verdict that does not hold is refused as
/// `not <verb>`, with the stop.
pub fn expect(
    project: &Project,
    capture: &mut Capture,
    decided: &check::Decided,
    (verb, command): (&str, &str),
    stated: Expect,
) -> Result<Verdict, CliError> {
    let (end, comparison, seeded) = decided;
    let pin = stated == Expect::Kept;
    let proven = pin && proof::reproduced(project, capture)?;
    let bug = capture.label == Label::Failure || capture.expect != Expect::Recorded;
    let end = end.clone().unwrap_or(ReplayEnd::Crashed(String::new()));
    let kept = capture.expect == Expect::Kept;
    match (comparison.verdict, end.target(), pin) {
        (Verdict::Same, _, false) if !bug => Ok(Verdict::Same),
        (Verdict::StillFails, _, false) if bug => Ok(Verdict::StillFails),
        // The stated outcome is the recorded one: it is correct (decision 305).
        (Verdict::Same, ReplayEnd::Outcome { outcome, .. }, false) => {
            hold(capture, outcome, bug);
            Ok(Verdict::Same)
        }
        (v @ (Verdict::Changed | Verdict::Fixed), ReplayEnd::Outcome { outcome, .. }, false)
            if v == Verdict::Fixed || !bug || kept =>
        {
            Ok(hold(capture, outcome, bug))
        }
        (Verdict::DifferentFailure, ReplayEnd::Outcome { outcome, .. }, true) if bug && proven => {
            Ok(hold(capture, outcome, bug))
        }
        (verdict, end, _) => {
            let mut stop = Stop::of(Some(end), verdict, capture, command);
            if let Some(stop) = &mut stop {
                stop.write_found(end, &project.root, capture.id.as_str())?;
            }
            let stop =
                stop.map_or_else(String::new, |stop| format!("\n{}", stop.lines().join("\n")));
            let detail = super::masked(&comparison.detail);
            let verdict = answer::verdict_text(verdict, *seeded, &answer::answered(capture), None);
            let only = if pin { PIN_RULE } else { "" };
            let next = super::fix::next_step(capture, Some(end), comparison.verdict, false);
            let next = next.map_or_else(String::new, |(next, flag)| {
                format!(". {next}: {command} {flag}")
            });
            let reason = format!("not {verb}: replay gives {verdict}: {detail}{only}{next}{stop}");
            Err(CliError::capture(&capture.id, reason))
        }
    }
}

/// Stores `outcome` as expected. A check with a bug now expects it: `Kept`.
fn hold(capture: &mut Capture, outcome: &Outcome, bug: bool) -> Verdict {
    set_expected(capture, outcome);
    if !bug {
        return Verdict::Same;
    }
    capture.expect = Expect::Kept;
    Verdict::Fixed
}

/// The one way a check reaches `reproit/kept/`, after `expect`: redaction,
/// fresh random values (decision 167), the shrink, the limit, and the scan.
pub fn finish(
    replay: &Replay,
    capture: &Capture,
    holds: Verdict,
    seeded: bool,
    shrink: Shrink,
    is_new: bool,
) -> Result<(Capture, PathBuf), CliError> {
    // Each replay of a check that still waits lasts the whole recorded wait,
    // and the minimizer would run up to 256 of them (trial 31). Such a check
    // is kept as it is: no shrink, and no search for the random values that
    // its verdict needs (decision 303).
    let waits = holds == Verdict::StillFails && capture.pending_wait_ms().is_some();
    let mut budget = if waits { 0 } else { MINIMIZER_REPLAYS };
    // A strict check must stay strict: seeded replay proves less.
    let mut verdict_of = |c: &Capture| {
        if seeded {
            check::decide(replay, c, true).map(|decided| decided.1.verdict)
        } else {
            replay.run(c, None).map(|ran| ran.1.verdict)
        }
    };
    // The rules of the project that `Project::find` read, so a run from a
    // subdirectory masks the same.
    let redactor = Redactor::new(replay.project.config.redact.clone());
    let capture = redacted(capture, &redactor, holds, &mut verdict_of)?;
    // Fresh values before the shrink, while the capture still has the
    // operation that drew each one: a later operation can still hold it.
    let draws = fresh::draws(&capture, app::fill_random)?;
    let mut capture = fresh::fresh(&capture, &draws, holds, &mut budget, &mut verdict_of)?;
    // The minimizer replays strictly, so it cannot shrink a seeded check.
    if shrink == Shrink::Yes && !seeded && !waits {
        let smaller = minimize::shrink(replay, &capture, holds, &mut budget)?;
        let masked = fresh::mask_orphans(&smaller, &capture)?;
        let masked_holds = verdict_of(&masked)? == holds;
        capture = if masked_holds { masked } else { smaller };
    }
    audit(&mut capture, &redactor);
    if is_new && !room_for_another(sink::kept_paths(replay.project)?.len()) {
        return Err(CliError::Usage(format!(
            "this repository already has {KEPT_CHECKS} kept checks: remove some first"
        )));
    }
    // The scan runs on the check as stored, after fresh random values.
    let findings = findings(&capture)?;
    if !findings.is_empty() {
        let reason = format!(
            "not kept: it holds data that looks secret. Add [redact] rules and record again:\n{}",
            findings.join("\n")
        );
        return Err(CliError::capture(&capture.id, reason));
    }
    let path = sink::write_kept(replay.project, &capture)?;
    Ok((capture, path))
}

/// `capture` with every stored value through the redaction of record, also
/// a value recorded before a rule named it (trial 13). A new mask that
/// changes the verdict is refused: the raw value must not be stored.
fn redacted(
    capture: &Capture,
    redactor: &Redactor,
    holds: Verdict,
    verdict_of: &mut dyn FnMut(&Capture) -> Result<Verdict, CliError>,
) -> Result<Capture, CliError> {
    let Some(masked) = redact_stored(capture, redactor) else {
        return Ok(capture.clone());
    };
    let verdict = verdict_of(&masked)?;
    if verdict == holds {
        return Ok(masked);
    }
    let reason = format!(
        "not kept: with the [redact] rules of reproit.toml, replay gives {verdict}, not {holds}. \
         A value that the rules mask now changes the verdict, and a kept check must not hold \
         it in clear. Record the request again under these rules"
    );
    Err(CliError::capture(&capture.id, reason))
}

/// `capture` as `redactor` masks it, or `None` when nothing changes. The key
/// rules are those of `set_expected`.
fn redact_stored(capture: &Capture, redactor: &Redactor) -> Option<Capture> {
    let same_key = capture.mask_key.is_some() && capture.mask_key.as_deref() == redactor.key_id();
    let mut masked = redactor.redact(capture.clone());
    let subjects = std::mem::replace(&mut masked.subjects, capture.subjects.clone());
    masked.mask_key.clone_from(&capture.mask_key);
    if masked == *capture {
        return None;
    }
    if same_key {
        add_subjects(&mut masked, subjects);
    } else {
        masked.mask_key = None;
    }
    Some(masked)
}

fn add_subjects(capture: &mut Capture, more: Vec<String>) {
    let all: BTreeSet<String> = capture.subjects.drain(..).chain(more).collect();
    capture.subjects = all.into_iter().collect();
}

/// The audit of a port as the check stores it. The value before a change is
/// gone from the check, often on purpose, so it is stored as a mask. The
/// value after is the stored one, or a mask when its place is gone.
fn audit(capture: &mut Capture, redactor: &Redactor) {
    let Some(mut ported) = capture.ported.take() else {
        return;
    };
    let stored = serde_json::to_value(&*capture).unwrap_or(Value::Null);
    let mask = |value: &Value| match value {
        Value::Null => Value::Null,
        Value::String(text) => Value::String(redactor.mask(text)),
        other => Value::String(redactor.mask(&other.to_string())),
    };
    for change in &mut ported.changes {
        change.before = mask(&change.before);
        let at = stored.pointer(&change.pointer).cloned();
        change.after = at.unwrap_or_else(|| mask(&change.after));
    }
    capture.ported = Some(ported);
}

/// Stores the replayed `outcome` as expected, masked as record masks it: the
/// app can make a value that record masks (decision 179). With the key that
/// made the capture's masks, later replay compares them exactly. Without it,
/// the capture names no key, so a mask matches any value (decision 158).
fn set_expected(capture: &mut Capture, outcome: &Outcome) {
    let same_key = compare::masker(capture).is_some();
    let redactor = buffer::rules_redactor();
    let (masked, subjects) = redactor.redact_outcome(outcome.clone(), &random_forms(capture));
    let new_masks = masked.headers != outcome.headers || masked.body != outcome.body;
    if same_key {
        add_subjects(capture, subjects.into_iter().collect());
    } else if new_masks {
        capture.mask_key = None;
    }
    capture.expected = masked;
}

fn print_report(report: &KeepReport) {
    let pin = report.expected.as_deref();
    let verdict = answer::verdict_text(report.verdict, report.seeded, &report.answered, pin);
    println!("kept {}: {verdict} -> {}", report.id, report.path);
    let (before, after) = (report.prefix_before, report.prefix_after);
    if after != before {
        println!("  minimized prefix: {before} -> {after} operations");
    }
    review::print_fields(&report.fields);
}

/// How `walk` writes paths: the key separator and the index brackets.
pub type PathStyle = (&'static str, &'static str, &'static str);
pub const JSON_PATH: PathStyle = (".", "[", "]");
const JSON_POINTER: PathStyle = ("/", "/", "");

/// Visits each leaf of `value` with its path. The review list and the scan
/// both use it, so neither skips a stored value.
pub fn walk(value: &Value, path: &str, style: PathStyle, visit: &mut dyn FnMut(&str, &Value)) {
    let (dot, open, close) = style;
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                walk(child, &format!("{path}{dot}{key}"), style, visit);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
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

/// The data in `capture` that looks secret, as `pointer: kind`.
fn findings(capture: &Capture) -> Result<Vec<String>, CliError> {
    // The scan must see it all, so a capture that cannot be read is not kept.
    let value = serde_json::to_value(capture).map_err(|error| {
        let reason = format!("not kept: the scan cannot read it: {error}");
        CliError::capture(&capture.id, reason)
    })?;
    Ok(scan_with(&app_data(value), &random_forms(capture)))
}

/// The capture without the fields that the recorder writes: IDs, times, call
/// keys, subject hashes, and clock and random results. A time or an ID of 13
/// to 19 digits passes the Luhn check of a card 1 time in 10.
fn app_data(mut capture: Value) -> Value {
    fn strip(value: &mut Value, keys: &[&str]) {
        if let Some(map) = value.as_object_mut() {
            map.retain(|key, _| !keys.contains(&key.as_str()));
        }
    }
    let recorder_keys = ["id", "captured_at_ms", "subjects", "mask_key", "crash"];
    strip(&mut capture, &recorder_keys);
    if let Some(ported) = capture.get_mut("ported") {
        strip(ported, &["from"]);
    }
    let Value::Object(map) = &mut capture else {
        return capture;
    };
    let operations = map
        .iter_mut()
        .flat_map(|(key, value)| match (key.as_str(), value) {
            ("startup" | "target", operation) => vec![operation],
            ("prefix" | "children", Value::Array(items)) => items.iter_mut().collect(),
            _ => Vec::new(),
        });
    for operation in operations {
        strip(operation, &["id", "parent", "span"]);
        let effects = operation.get_mut("effects").and_then(Value::as_array_mut);
        for effect in effects.into_iter().flatten() {
            strip(effect, &["seq", "call_key", "at_us"]);
            if matches!(effect["kind"].as_str(), Some("clock" | "random")) {
                strip(effect, &["result"]);
            }
        }
    }
    capture
}

/// Every string in `value` that looks secret. A value in `random` passes
/// under a secret name: it is a fresh random value that `keep` made.
fn scan_with(value: &Value, random: &BTreeSet<String>) -> Vec<String> {
    let mut findings = Vec::new();
    walk(value, "", JSON_POINTER, &mut |pointer, leaf| {
        // A card number can also be a JSON number, as an integer or an f64.
        // A typed date, time, bytes, or ID holds none (decision 249).
        let card = match leaf {
            Value::Number(number) => pii::card_number(number).is_some(),
            Value::String(text) => pii::find(text).iter().any(|f| f.kind == pii::Kind::Card),
            _ => false,
        };
        // The values above the leaf, as redaction reads them.
        let above = pointer.match_indices('/').map(|(at, _)| &pointer[..at]);
        let mut typed = above.filter_map(|path| value.pointer(path));
        if card && !typed.any(pii::holds_no_card) {
            findings.push(format!("  {pointer}: card number"));
        }
        let Some(text) = leaf.as_str() else { return };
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
    let query = text.split_once('?').map_or("", |(_, query)| query);
    let card = pairs_hold_card(query, true);
    let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
    if let Some((name, _)) = pairs.find(|(n, v)| is_secret(n, card) && unmasked(v)) {
        return Some(name);
    }
    // A header is a `[name, value]` pair.
    let name_of = |p: &str| root.pointer(&format!("{p}/0"));
    let pair = pointer.strip_suffix("/1").and_then(name_of);
    let header = pair.and_then(Value::as_str).filter(|n| is_secret_header(n));
    let key = || secret_key(root, pointer);
    header.or_else(key).filter(|_| unmasked(text))
}

/// The first key on `pointer` that is secret in its object. Here a card is
/// masked already, so a mask next to a card expiry counts as a card.
fn secret_key<'a>(root: &Value, pointer: &'a str) -> Option<&'a str> {
    let mut parent = Some(root);
    pointer.split('/').skip(1).find(|key| {
        let expiry = card_field(key) == Some(CardField::Expiry);
        let members = parent.and_then(Value::as_object).filter(|_| expiry);
        let card = members.is_some_and(|map| holds_card(map.iter().map(|(k, v)| (&**k, v)), true));
        parent = parent.and_then(|value| match value {
            Value::Array(items) => key.parse().ok().and_then(|at: usize| items.get(at)),
            value => value.get(*key),
        });
        is_secret(key, card)
    })
}

fn allowed(kind: &str, found: &str) -> bool {
    let token = found.split_whitespace().last().unwrap_or(found);
    let domain = found.rsplit_once('@').map(|(_, domain)| domain);
    let reserved = kind == "email" && domain.is_some_and(pii::is_reserved_domain);
    is_masked(token) || found.contains("redacted-") || reserved
}

/// The kept success with the same corpus key (route, status, and effect
/// kinds) as a new success capture: keep holds one success per key.
fn corpus_twin<'a>(kept: &'a [(PathBuf, Capture)], capture: &Capture) -> Option<&'a Capture> {
    let key = (capture.label == Label::Success).then(|| corpus_key(capture))?;
    kept.iter().map(|(_, other)| other).find(|other| {
        other.label == Label::Success && other.id != capture.id && corpus_key(other) == key
    })
}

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
    use reproit_record::config::Config;
    use reproit_record::{Body, PortChange, Ported};

    use super::*;

    /// Decision 281: `--expect` takes one status, at and inside its bounds.
    #[test]
    fn expect_takes_one_status_and_not_with_expect_failure() {
        for status in [100, 200, 599] {
            assert_eq!(
                stated(Some(status), false).unwrap(),
                Expect::Status { status }
            );
        }
        assert_eq!(stated(None, true).unwrap(), Expect::Kept);
        assert_eq!(stated(None, false).unwrap(), Expect::Recorded);
        for (status, failure) in [(Some(99), false), (Some(600), false), (Some(200), true)] {
            assert!(stated(status, failure).is_err(), "{status:?}");
        }
    }

    fn scan(value: &Value) -> Vec<String> {
        scan_with(value, &BTreeSet::new())
    }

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
        let difference = |now: &Outcome| {
            let end = ReplayEnd::Outcome {
                outcome: now.clone(),
                handled: true,
                peak_memory_bytes: None,
            };
            let comparison = compare::compare(&capture, &end, &[]);
            (comparison.verdict == Verdict::Changed).then_some(comparison.detail)
        };
        assert_eq!(difference(&replayed), None);
        let changed = serde_json::json!({"at": STAMP, "text": STAMP.to_string(), "n": 2});
        let changed = Outcome::new(200, vec![], body(changed), None);
        assert_eq!(difference(&changed).unwrap(), "$.n: 1 became 2");
    }

    fn findings_in(text: &str) -> Vec<String> {
        scan(&Value::String(text.to_owned()))
    }

    /// Decision 197: the scan refuses a raw card expiry next to a card, also
    /// next to a card that is masked now, and keeps a JWT `exp` claim and
    /// `cache_expiry` with no card next to them.
    #[test]
    fn the_scan_refuses_a_card_expiry_only_next_to_a_card() {
        let mask = Redactor::with_key(reproit_record::config::Redact::default(), None)
            .mask("4242424242424242");
        let value = serde_json::json!({"card": {"number": mask, "exp": "12/30"},
            "claims": {"sub": "7", "exp": "1735689600"}, "cache": {"cache_expiry": "2026-01-01"},
            "url": format!("/pay?number={mask}&exp_month=12"), "plain": "/pay?exp=12"});
        assert_eq!(
            scan(&value),
            [
                "  /card/exp: a value under the secret name exp",
                "  /url: a value under the secret name exp_month",
            ]
        );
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

    /// Regression (decision 249): a typed date whose milliseconds pass the
    /// Luhn check is no card, and the same number in a plain field is one.
    #[test]
    fn a_typed_date_is_no_card_and_a_plain_number_is_one() {
        let value = serde_json::json!({"row": {"at": {"$date_ms": 1_796_652_430_127_u64},
            "big": {"$date": {"$numberLong": "253402300800002"}}},
            "ms": 1_796_652_430_127_u64, "long": {"$numberLong": "4111111111111111"}});
        assert_eq!(
            scan(&value),
            ["  /long/$numberLong: card number", "  /ms: card number"]
        );
    }

    /// Regression (trial 11): keep accepted a dotted card, a Maestro card,
    /// and the brands that the detector did not know. Now (decisions 179
    /// and 187) a card is a number of 13 to 19 digits that passes the Luhn
    /// check, with one kind of separator.
    #[test]
    fn every_card_form_is_refused() {
        let card = ["  : card number"];
        for text in [
            "4111.1111.1111.1111",
            "6759649826438453",
            "6759649826438453003",
            // Regression (trial 13): `/` and 2 spaces.
            "4111/1111/1111/1111",
            "4111  1111  1111  1111",
            "5018123456789014",
            "8170123456789012",
            "6500021234567890127",
            // No brand has these prefixes. An ID that passes the Luhn check
            // is refused: the owner chose this false positive.
            "7012345678901232",
            "9012345678901238",
            // Regression (trial 14): URL-encoded spaces, a tab, and an
            // encoded `=` before the number.
            "4000+0566+5566+5556",
            "6011%200009%209013%209424",
            "4111\t1111\t1111\t1111",
            "card%5Bnumber%5D%3D4242424242424242",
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
            // A date, a version, and a number that mixes separators.
            "2024/01/15",
            "1.2.3.4",
            "4111 1111-1111.1111",
            "411\t11111\t11111\t111",
        ] {
            assert_eq!(findings_in(text), Vec::<String>::new(), "{text}");
        }
        let numbers = serde_json::json!({"price": 4111.11, "at_us": 1_796_286_916_351_234_u64,
            "short": 411_111_111_117_u64, "neg": -4_111_111_111_111_111_i64});
        assert_eq!(scan(&numbers), Vec::<String>::new());
    }

    /// Regression (decision 187): a card next to an expiry date or a path
    /// segment was kept, because its run failed the card rule as a whole.
    #[test]
    fn a_card_inside_a_longer_run_is_refused() {
        let card = ["  : card number"];
        for text in [
            "4111 1111 1111 1111 12/25",
            "/cards/4111111111111111/2",
            "2024/01/15 1.2.3.4 4111 1111 1111 1111",
        ] {
            assert_eq!(findings_in(text), card, "{text}");
        }
        for text in ["2024/01/15/2025/02/13", "1.2.3.4.5.6.7.8.9.1.2.3.3"] {
            assert_eq!(findings_in(text), Vec::<String>::new(), "{text}");
        }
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

    /// The redactor of an example app, with its rules and no key.
    fn example_redactor(app: &str) -> Redactor {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let config = Config::load(&root.join(app).join("reproit.toml")).unwrap();
        Redactor::with_key(config.redact, None)
    }

    /// The example checks are from before default masking (decision 244),
    /// so keep masks them once. A check that keep masked does not change
    /// when keep masks it again, so keep adds no replay for it.
    #[test]
    fn redaction_of_a_kept_example_check_changes_it_once() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        for app in ["todo-axum", "todo-express"] {
            let redactor = example_redactor(app);
            for entry in std::fs::read_dir(root.join(app).join("reproit/kept")).unwrap() {
                let bytes = std::fs::read(entry.unwrap().path()).unwrap();
                let kept = reproit_record::decode_capture(&bytes).unwrap();
                let masked = redact_stored(&kept, &redactor).unwrap_or(kept);
                assert_eq!(
                    redact_stored(&masked, &redactor),
                    None,
                    "{app} {}",
                    masked.id
                );
            }
        }
    }

    /// Regression (trial 13, section 8): a capture recorded before the
    /// `$.name` rule held a name, and `port --set` stored it as the value
    /// before the change. Keep and port now mask the whole check with the
    /// rules of today, and the audit holds a mask in place of the old value.
    #[test]
    fn a_name_from_before_its_rule_is_masked_everywhere() {
        const NAME: &str = "Dag Hammar";
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let entry = std::fs::read_dir(root.join("todo-axum/reproit/kept")).unwrap();
        let bytes = std::fs::read(entry.into_iter().next().unwrap().unwrap().path()).unwrap();
        let mut capture = reproit_record::decode_capture(&bytes).unwrap();
        let body = Body::Json {
            value: serde_json::json!({"name": NAME, "note": "hi"}),
        };
        capture.expected.body = body.clone();
        capture.target.outcome.body = body;
        capture.ported = Some(Ported {
            from: capture.id.clone(),
            changes: vec![PortChange {
                pointer: "/expected/body/value/note".into(),
                before: serde_json::json!(NAME),
                after: serde_json::json!("hi"),
            }],
        });
        let rules = reproit_record::config::Redact {
            fields: vec!["$.name".to_owned().try_into().unwrap()],
            ..reproit_record::config::Redact::default()
        };
        let redactor = Redactor::with_key(rules, None);
        let mut masked = redact_stored(&capture, &redactor).expect("the name is masked");
        audit(&mut masked, &redactor);
        let text = serde_json::to_string(&masked).unwrap();
        assert!(!text.contains("Hammar"), "{text}");
        let change = &masked.ported.as_ref().unwrap().changes[0];
        assert!(is_masked(change.before.as_str().unwrap()), "{change:?}");
        assert_eq!(change.after, "hi", "the value at its place in the check");
        assert_eq!(
            masked.mask_key, None,
            "a mask from another key matches any value"
        );
        // A place that is gone gets a mask, and an added value has no before.
        masked.ported.as_mut().unwrap().changes = vec![PortChange {
            pointer: "/prefix/40/input".into(),
            before: Value::Null,
            after: serde_json::json!({"path": "/users/Dag"}),
        }];
        audit(&mut masked, &redactor);
        let change = &masked.ported.as_ref().unwrap().changes[0];
        assert_eq!(change.before, Value::Null);
        assert!(is_masked(change.after.as_str().unwrap()), "{change:?}");
    }

    /// Regression (trial 15): a kept check held the card expiry under
    /// `card.exp` in clear, with no `[redact]` rule for it. Keep masks the
    /// whole check again, and the default rules hide expiry and CVC.
    #[test]
    fn a_kept_check_holds_no_card_expiry_or_cvc() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let entry = std::fs::read_dir(root.join("todo-axum/reproit/kept")).unwrap();
        let bytes = std::fs::read(entry.into_iter().next().unwrap().unwrap().path()).unwrap();
        let mut capture = reproit_record::decode_capture(&bytes).unwrap();
        let card = serde_json::json!({"card": {"number": "4242424242424242", "exp": "12/30",
            "exp_month": 12, "exp_year": 2030, "cvc": "123", "cvv2": "9876"}});
        capture.target.input = reproit_record::Input::Http {
            method: "POST".into(),
            path: "/orders".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: Body::Json { value: card },
        };
        let mut masked = redact_stored(&capture, &example_redactor("todo-axum")).unwrap();
        audit(&mut masked, &example_redactor("todo-axum"));
        let reproit_record::Input::Http { body, .. } = &masked.target.input else {
            panic!("http input expected");
        };
        let Body::Json { value } = body else {
            panic!("json body expected: {body:?}");
        };
        for field in ["number", "exp", "exp_month", "exp_year", "cvc", "cvv2"] {
            let stored = &value["card"][field];
            assert!(stored.as_str().is_some_and(is_masked), "{field}: {value}");
        }
        let text = serde_json::to_string(&masked).unwrap();
        for clear in ["12/30", "4242424242424242"] {
            assert!(!text.contains(clear), "{clear}: {text}");
        }
        assert_eq!(findings(&masked).unwrap(), Vec::<String>::new());
    }
}
