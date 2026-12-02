//! `reproit prune`: deletes expired captures from any sink. A capture
//! expires after `[sink] retention_days` (30 by default), unless a triage
//! item references it: the failures of a triaged error identity move from
//! `captures/` to `triaged/`, which no lifecycle rule expires. It also
//! deletes wanted entries that `want` left behind. For `dir` it is the only
//! method. For `s3`, `gcs`, and `azure` the bucket rule from `init` does the
//! same for `captures/`.

use std::collections::HashSet;
use std::process::ExitCode;

use reproit_engine::sink::Store;
use reproit_engine::wanted::{self, Entry};
use reproit_record::limits::RETENTION_DAYS;
use reproit_record::{ErrorIdentity, Label, decode_capture};
use serde::Serialize;

use crate::commands::print;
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
    /// Expired captures and wanted entries deleted.
    pub deleted: Vec<String>,
    pub kept: usize,
}

pub fn run(_args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    let days = (project.config.sink.as_ref())
        .map_or(RETENTION_DAYS, reproit_record::config::Sink::retention_days);
    let store = project.store()?;
    let triaged: HashSet<String> = sink::names(&store, "triage/")?.into_iter().collect();
    let now = now_ms();
    let cutoff_ms = now.saturating_sub(u64::from(days) * DAY_MS);
    let mut sweep = sweep(
        &store,
        &triaged,
        Some(cutoff_ms),
        &mut sink::Keys::default(),
    )?;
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
        println!("deleted {deleted}, kept {kept}, moved {moved} triaged captures ({days} days)");
    }))
}

/// Moves each failure under `captures/` whose error identity is in
/// `triaged` to `triaged/`. With `cutoff_ms`, deletes the other captures
/// that ended before it. A capture that opens but does not decode is kept.
pub fn sweep(
    store: &Store,
    triaged: &HashSet<String>,
    cutoff_ms: Option<u64>,
    keys: &mut sink::Keys,
) -> Result<Sweep, CliError> {
    let mut sweep = Sweep::default();
    for key in store.list("captures/")? {
        let Some(bytes) = store.get(&key)? else {
            continue;
        };
        let Ok(capture) = decode_capture(&keys.open(&bytes, &key)?) else {
            sweep.kept += 1;
            continue;
        };
        let error = capture.target.outcome.error.as_ref();
        let identity = error.map(ErrorIdentity::key);
        if capture.label == Label::Failure && identity.is_some_and(|key| triaged.contains(&key)) {
            // Written before the delete, so a failure in between loses nothing.
            store.put(&format!("triaged/{}.json", capture.id), &bytes)?;
            store.delete(&key)?;
            sweep.moved.push(capture.id.to_string());
        } else if cutoff_ms.is_some_and(|cutoff| capture.captured_at_ms < cutoff) {
            store.delete(&key)?;
            sweep.deleted.push(key);
        } else {
            sweep.kept += 1;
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
        let sweep = sweep(&store, &triaged, Some(cutoff), &mut keys()).unwrap();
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
}
