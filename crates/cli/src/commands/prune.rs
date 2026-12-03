//! `reproit prune`: deletes expired captures from any sink. A capture
//! expires after `[sink] retention_days` (30 by default), unless an open
//! triage group references it: the failures of its error identity move from
//! `captures/` to `triaged/`, which no lifecycle rule expires. A bucket rule
//! cannot read the state of a group, so when a group is fixed or ignored its
//! failures move back to `captures/` and expire like the others. No capture
//! stays longer than `RETENTION_DAYS_MAX`, open group or not. It also
//! deletes wanted entries that `want` left behind. For `dir` it is the only
//! method. For `s3`, `gcs`, and `azure` the bucket rules from `init` do the
//! same, counted from the last move.

use std::collections::HashSet;
use std::process::ExitCode;

use reproit_engine::sink::Store;
use reproit_engine::wanted::{self, Entry};
use reproit_record::limits::{RETENTION_DAYS, RETENTION_DAYS_MAX};
use reproit_record::{ErrorIdentity, Label, decode_capture};
use serde::Serialize;

use crate::commands::{print, triage};
use crate::config::Project;
use crate::error::CliError;
use crate::sink;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(clap::Args, Debug)]
pub struct Args {}

#[derive(Debug, Default, Serialize)]
pub struct Sweep {
    /// Captures moved to `triaged/`.
    pub moved: Vec<String>,
    /// Captures of fixed or ignored groups moved back to `captures/`.
    pub released: Vec<String>,
    /// Expired captures and wanted entries deleted.
    pub deleted: Vec<String>,
    pub kept: usize,
}

pub fn run(_args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let days = (project.config.sink.as_ref())
        .map_or(RETENTION_DAYS, reproit_record::config::Sink::retention_days);
    let store = project.store()?;
    let now = now_ms();
    let before = |days: u32| now.saturating_sub(u64::from(days) * DAY_MS);
    let cutoffs = Some((before(days), before(RETENTION_DAYS_MAX)));
    let keys = &mut sink::Keys::default();
    let mut sweep = sweep(&store, &open_groups(&store)?, cutoffs, keys)?;
    for key in store.list("wanted/")? {
        let bytes = store.get(&key)?;
        let entry = bytes.and_then(|bytes| serde_json::from_slice::<Entry>(&bytes).ok());
        if entry.is_none_or(|entry| wanted::expired(&entry, now)) {
            store.delete(&key)?;
            sweep.deleted.push(key);
        }
    }
    Ok(print(json, &sweep, |sweep| {
        let (moved, deleted, kept) = (sweep.moved.len(), sweep.deleted.len(), sweep.kept);
        let released = sweep.released.len();
        println!(
            "deleted {deleted}, kept {kept}, moved {moved} captures of open triage groups to \
             triaged/ and {released} of fixed or ignored groups back to captures/ ({days} days)"
        );
    }))
}

/// The error identities of open triage groups.
pub fn open_groups(store: &Store) -> Result<HashSet<String>, CliError> {
    let mut open = HashSet::new();
    for identity in sink::names(store, "triage/")? {
        if triage::read(store, &identity)?.holds_captures() {
            open.insert(identity);
        }
    }
    Ok(open)
}

/// Keeps the failures of the `open` error identities under `triaged/`, and
/// all other captures under `captures/`. With `cutoffs_ms` (retention, and
/// the most days), deletes the captures outside `open` that ended before the
/// first, and every capture that ended before the second. A capture that
/// opens but does not decode is kept.
pub fn sweep(
    store: &Store,
    open: &HashSet<String>,
    cutoffs_ms: Option<(u64, u64)>,
    sealed: &mut sink::Keys,
) -> Result<Sweep, CliError> {
    let mut sweep = Sweep::default();
    // Listed first, so a moved capture is not seen twice.
    let mut keys = store.list("captures/")?;
    keys.extend(store.list("triaged/")?);
    for key in keys {
        let Some(bytes) = store.get(&key)? else {
            continue;
        };
        let plain = sealed.open(&bytes, &key)?;
        let Ok(capture) = decode_capture(&plain) else {
            sweep.kept += 1;
            continue;
        };
        // A triage item from before decision 178 is stored under the key
        // with the line, and it still holds the captures that have it.
        let error = capture.target.outcome.error.as_ref();
        let in_open = |e: &ErrorIdentity| open.contains(&e.key()) || open.contains(&e.legacy_key());
        let held = capture.label == Label::Failure && error.is_some_and(in_open);
        let to = if held { "triaged/" } else { "captures/" };
        let (retention, most) = cutoffs_ms.unwrap_or_default();
        let at = capture.captured_at_ms;
        if (!held && at < retention) || at < most {
            sink::delete_capture(store, &key, &plain)?;
            sweep.deleted.push(key);
        } else if key.starts_with(to) {
            sweep.kept += 1;
        } else {
            // Written before the delete, so a failure in between loses nothing.
            store.put(&format!("{to}{}.json", capture.id), &bytes)?;
            store.delete(&key)?;
            let moves = if held {
                &mut sweep.moved
            } else {
                &mut sweep.released
            };
            moves.push(capture.id.to_string());
        }
    }
    Ok(sweep)
}

pub fn now_ms() -> u64 {
    let elapsed = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use reproit_engine::sink::seal::{Opener, Seal, generate};
    use reproit_record::{Body, Capture, ErrorIdentity, Outcome, encode_capture};

    use super::*;

    /// A key pair made at run time, so no private key is committed.
    static KEYS: LazyLock<(String, String)> = LazyLock::new(generate);

    fn keys() -> sink::Keys {
        sink::Keys(Some(Opener::parse(Some(&KEYS.1)).unwrap()))
    }

    fn capture(id: &str, at_ms: u64, error: Option<&str>) -> Vec<u8> {
        // Any kept check of the example works as a base.
        let kept = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/todo-axum/reproit/kept");
        let path = std::fs::read_dir(kept)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut capture: Capture =
            reproit_record::decode_capture(&std::fs::read(path).unwrap()).unwrap();
        capture.id = id.to_owned().try_into().unwrap();
        capture.captured_at_ms = at_ms;
        let error = error.map(|frame| ErrorIdentity {
            error_type: "panic".into(),
            frame: frame.into(),
            route: "GET /x".into(),
            function: String::new(),
            message: String::new(),
        });
        capture.label = if error.is_some() {
            Label::Failure
        } else {
            Label::Success
        };
        capture.target.outcome = Outcome::new(500, vec![], Body::Empty, error);
        let seal = Seal::parse(&KEYS.0).unwrap();
        seal.seal(&encode_capture(&capture).unwrap()).unwrap()
    }

    #[test]
    fn retention_holds_at_the_cutoff_and_triaged_failures_move() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let cutoff = 10 * DAY_MS;
        store
            .put("captures/s-at.json", &capture("s-at", cutoff, None))
            .unwrap();
        store
            .put("captures/s-old.json", &capture("s-old", cutoff - 1, None))
            .unwrap();
        store
            .put("captures/f-old.json", &capture("f-old", 0, Some("a.rs:1")))
            .unwrap();
        store
            .put(
                "captures/f-new.json",
                &capture("f-new", cutoff, Some("b.rs:2")),
            )
            .unwrap();
        let opened = keys().open(&capture("x", 0, Some("a.rs:1")), "x").unwrap();
        let triaged_key = decode_capture(&opened).unwrap();
        let triaged_key = triaged_key.target.outcome.error.unwrap().key();
        let triaged = HashSet::from([triaged_key]);
        let sweep = sweep(&store, &triaged, Some((cutoff, 0)), &mut keys()).unwrap();
        assert_eq!(sweep.moved, ["f-old"]);
        assert_eq!(sweep.deleted, ["captures/s-old.json"]);
        assert_eq!(sweep.kept, 2);
        assert_eq!(
            store.list("captures/").unwrap(),
            ["captures/f-new.json", "captures/s-at.json"]
        );
        assert_eq!(store.list("triaged/").unwrap(), ["triaged/f-old.json"]);

        let other = Opener::parse(Some(&generate().1)).unwrap();
        let swept = super::sweep(&store, &triaged, None, &mut sink::Keys(Some(other)));
        let text = swept.unwrap_err().to_string();
        assert!(
            text.contains("The key must match [sink] public_key"),
            "{text}"
        );
    }

    /// A triage item made before decision 178 is named by the key with the
    /// line. It still holds the captures that have that line, and no other.
    #[test]
    fn an_old_triage_key_still_holds_its_captures() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        store
            .put(
                "captures/f-93.json",
                &capture("f-93", 0, Some("server.js:93")),
            )
            .unwrap();
        store
            .put(
                "captures/f-94.json",
                &capture("f-94", 0, Some("server.js:94")),
            )
            .unwrap();
        let opened = keys().open(&capture("x", 0, Some("server.js:93")), "x");
        let old = decode_capture(&opened.unwrap()).unwrap();
        let old = old.target.outcome.error.unwrap().legacy_key();
        let sweep = sweep(&store, &HashSet::from([old]), None, &mut keys()).unwrap();
        assert_eq!(sweep.moved, ["f-93"]);
        assert_eq!(store.list("captures/").unwrap(), ["captures/f-94.json"]);
    }

    fn identity(frame: &str) -> String {
        let opened = keys().open(&capture("x", 0, Some(frame)), "x").unwrap();
        let capture = decode_capture(&opened).unwrap();
        capture.target.outcome.error.unwrap().key()
    }

    /// Regression (step 13 adoption trial 8): an ignored group kept its
    /// captures forever.
    #[test]
    fn only_open_triage_groups_hold_their_captures() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::Local(dir.path().to_path_buf());
        let groups = [
            ("open.rs:1", None),
            ("open.rs:2", Some("open")),
            ("odd.rs:1", Some("odd")),
        ];
        let closed = [
            ("fixed.rs:1", Some("fixed")),
            ("ignored.rs:1", Some("ignored")),
        ];
        for (frame, state) in groups.iter().chain(&closed) {
            let item = serde_json::json!({"priority": null, "assignee": null, "state": state});
            let key = format!("triage/{}.json", identity(frame));
            store.put(&key, item.to_string().as_bytes()).unwrap();
        }
        let open = open_groups(&store).unwrap();
        let expected: HashSet<String> = groups.iter().map(|(frame, _)| identity(frame)).collect();
        assert_eq!(open, expected);
        let cutoff = 10 * DAY_MS;
        let put = |key: &str, at: u64, frame: &str| {
            let id = key.split(['/', '.']).nth(1).unwrap();
            store.put(key, &capture(id, at, Some(frame))).unwrap();
        };
        put("triaged/f-open.json", 0, "open.rs:1");
        put("triaged/f-fixed-old.json", cutoff - 1, "fixed.rs:1");
        put("triaged/f-ignored-at.json", cutoff, "ignored.rs:1");
        // A triage update releases the captures and deletes none.
        let update = sweep(&store, &open, None, &mut keys()).unwrap();
        assert_eq!(update.released, ["f-fixed-old", "f-ignored-at"]);
        assert_eq!(update.deleted, Vec::<String>::new());
        put("triaged/f-late.json", cutoff, "ignored.rs:1");
        put("triaged/f-late-old.json", cutoff - 1, "fixed.rs:1");
        let pruned = sweep(&store, &open, Some((cutoff, 0)), &mut keys()).unwrap();
        assert_eq!(pruned.released, ["f-late"]);
        assert_eq!(
            pruned.deleted,
            ["captures/f-fixed-old.json", "triaged/f-late-old.json"]
        );
        assert_eq!(store.list("triaged/").unwrap(), ["triaged/f-open.json"]);
        assert_eq!(
            store.list("captures/").unwrap(),
            ["captures/f-ignored-at.json", "captures/f-late.json"]
        );
        // The most days hold for an open group too.
        let most = sweep(&store, &open, Some((0, 1)), &mut keys()).unwrap();
        assert_eq!(most.deleted, ["triaged/f-open.json"]);
    }
}
