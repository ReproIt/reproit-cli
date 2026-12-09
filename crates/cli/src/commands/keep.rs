//! `reproit keep`: replays a capture and writes it to `reproit/kept/`. A
//! `same` success and a `still_fails` failure (shrunk) are kept as they are. A
//! `changed` success or a `fixed` failure is kept with the new outcome as
//! expected. Kept checks are committed to git, so each one goes through the
//! rules of redaction, fresh random values, and a scan for secrets first.

use crate::stdout::outln;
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
    let recorded = (stated == Expect::Recorded).then_some(decided.1.verdict);
    Ok(KeepReport {
        id: capture.id.to_string(),
        verdict: recorded.unwrap_or(holds),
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
            let next = next.map(|(next, flag)| format!(". {next}: {command} {flag}"));
            let next = next.unwrap_or_default();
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
    let findings = findings(&capture)?.join("\n");
    if !findings.is_empty() {
        let reason = format!(
            "not kept: it holds data that looks secret. Add [redact] rules and record again:\n\
             {findings}"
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
    outln!("kept {}: {verdict} -> {}", report.id, report.path);
    let (before, after) = (report.prefix_before, report.prefix_after);
    if after != before {
        outln!("  minimized prefix: {before} -> {after} operations");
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
mod tests;
