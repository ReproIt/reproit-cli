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
use reproit_record::{Label, decode_capture};
use serde::Serialize;

use crate::commands::print_json;
use crate::config::Project;
use crate::error::CliError;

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
    let triaged: HashSet<String> = (store.list("triage/")?.into_iter())
        .filter_map(|key| {
            Some(
                key.strip_prefix("triage/")?
                    .strip_suffix(".json")?
                    .to_owned(),
            )
        })
        .collect();
    let now = now_ms();
    let mut sweep = sweep(
        &store,
        &triaged,
        Some(now.saturating_sub(u64::from(days) * DAY_MS)),
    )?;
    for key in store.list("wanted/")? {
        let entry = store
            .get(&key)?
            .and_then(|bytes| serde_json::from_slice::<Entry>(&bytes).ok());
        if entry.is_none_or(|entry| wanted::expired(&entry, now)) {
            store.delete(&key)?;
            sweep.deleted.push(key);
        }
    }
    if json {
        print_json(&sweep);
    } else {
        let (moved, deleted, kept) = (sweep.moved.len(), sweep.deleted.len(), sweep.kept);
        println!("deleted {deleted}, kept {kept}, moved {moved} triaged captures ({days} days)");
    }
    Ok(ExitCode::SUCCESS)
}

/// Moves each failure under `captures/` whose error identity is in
/// `triaged` to `triaged/`. With `cutoff_ms`, deletes the other captures
/// that ended before it. A capture that does not decode is kept.
pub fn sweep(
    store: &Store,
    triaged: &HashSet<String>,
    cutoff_ms: Option<u64>,
) -> Result<Sweep, CliError> {
    let mut sweep = Sweep::default();
    for key in store.list("captures/")? {
        let Some(bytes) = store.get(&key)? else {
            continue;
        };
        let Ok(capture) = decode_capture(&bytes) else {
            sweep.kept += 1;
            continue;
        };
        let identity = capture
            .target
            .outcome
            .error
            .as_ref()
            .map(reproit_record::ErrorIdentity::key);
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

fn now_ms() -> u64 {
    let elapsed = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use reproit_record::{Body, Capture, ErrorIdentity, Outcome, encode_capture};

    use super::*;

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
        encode_capture(&capture).unwrap()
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
        let triaged_key = decode_capture(&capture("x", 0, Some("a.rs:1"))).unwrap();
        let triaged_key = triaged_key.target.outcome.error.unwrap().key();
        let sweep = sweep(&store, &HashSet::from([triaged_key]), Some(cutoff)).unwrap();
        assert_eq!(sweep.moved, ["f-old"]);
        assert_eq!(sweep.deleted, ["captures/s-old.json"]);
        assert_eq!(sweep.kept, 2);
        assert_eq!(
            store.list("captures/").unwrap(),
            ["captures/f-new.json", "captures/s-at.json"]
        );
        assert_eq!(store.list("triaged/").unwrap(), ["triaged/f-old.json"]);
    }
}
