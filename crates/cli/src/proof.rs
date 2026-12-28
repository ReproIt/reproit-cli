//! The proof that redaction does not stop the failure of a capture: a replay that reproduced the
//! recorded result with the masked values. Without it, replay cannot tell a fix from a masked value
//! that the app needs.
//!
//! A proof is a hash of the capture content. The local state holds it in the cache folder, and a
//! kept check carries it, so that `check` on another machine gives the same verdict.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use reproit_record::Capture;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::project::Project;

/// The recorded value of a kept check that holds its proof. An app cannot read this name.
pub const PROOF: &str = "reproit:proof";
/// The recorded values that `--value` replaced, during a replay only.
pub const BASIS: &str = "reproit:basis";
/// The most proofs that the local state holds. The oldest go first.
pub const MAX_PROOFS: usize = 1000;

/// What a replay knows about the proof of its capture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proof {
    pub fingerprint: String,
    /// A replay of this content reproduced the recorded result before.
    pub proven: bool,
    /// The run has no `--answer` and no `--value`, so its result can be a proof.
    pub pristine: bool,
}

impl Proof {
    /// The proof of `capture`, from the capture itself or from the state of `project`.
    #[must_use]
    pub fn of(project: &Project, capture: &Capture, no_answers: bool) -> Self {
        let fingerprint = fingerprint(capture);
        let carried = capture.ticks.values.get(PROOF).and_then(|v| v.first()?.as_str());
        let proven = !fingerprint.is_empty()
            && (carried == Some(&fingerprint) || folder(project).join(&fingerprint).is_file());
        let pristine =
            no_answers && capture.answers.is_empty() && !capture.ticks.values.contains_key(BASIS);
        Self { fingerprint, proven, pristine }
    }
}

/// The hash of what the capture holds and replay reads. The name, the answers, and the values of
/// `--value` are not part of it, so that a proof of a run without them counts for a run with them.
/// Empty when the capture cannot be encoded, which proves nothing.
#[must_use]
pub fn fingerprint(capture: &Capture) -> String {
    let mut content = capture.clone();
    content.name = None;
    content.answers.clear();
    content.ticks.values.remove(PROOF);
    let basis = content.ticks.values.remove(BASIS).unwrap_or_default();
    for (name, recorded) in basis.first().and_then(Value::as_object).into_iter().flatten() {
        match recorded.as_array() {
            Some(values) => content.ticks.values.insert(name.clone(), values.clone()),
            None => content.ticks.values.remove(name),
        };
    }
    // A capture of an earlier version gets new placeholders in these texts at each load.
    let error = content.outcome.error.iter_mut();
    let texts = error.flat_map(|e| [Some(&mut e.message), e.frame.as_mut()]).flatten();
    texts.chain(content.outcome.capture_reason.as_mut()).for_each(forget_placeholders);
    let Ok(bytes) = serde_json::to_vec(&content) else { return String::new() };
    Sha256::digest(bytes).iter().fold(String::new(), |mut hex, byte| {
        // A write to a `String` cannot fail.
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// Writes each `tok_<hex>` as `tok_`.
fn forget_placeholders(text: &mut String) {
    let mut parts = text.split("tok_");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        out.push_str("tok_");
        out.push_str(part.trim_start_matches(|c: char| c.is_ascii_hexdigit()));
    }
    *text = out;
}

/// Notes in the capture what `--value` is about to replace.
pub fn note_override<'a>(capture: &mut Capture, names: impl Iterator<Item = &'a String>) {
    let mut recorded = Map::new();
    for name in names {
        let values = capture.ticks.values.get(name);
        recorded.insert(name.clone(), values.map_or(Value::Null, |v| v.clone().into()));
    }
    if !recorded.is_empty() {
        capture.ticks.values.insert(BASIS.to_owned(), vec![recorded.into()]);
    }
}

/// Makes `capture` the content of a kept check: with a proof of that content when `proven`, and
/// with none otherwise.
pub fn keep_in(capture: &mut Capture, proven: bool) {
    capture.ticks.values.remove(PROOF);
    capture.ticks.values.remove(BASIS);
    if proven {
        carry(capture, fingerprint(capture));
    }
}

/// Stores `fingerprint` in the capture.
pub fn carry(capture: &mut Capture, fingerprint: String) {
    capture.ticks.values.insert(PROOF.to_owned(), vec![fingerprint.into()]);
}

/// Stores a proof in the state of `project`.
///
/// # Errors
/// The cache folder cannot be written.
pub fn record(project: &Project, fingerprint: &str) -> Result<()> {
    let folder = folder(project);
    let path = folder.join(fingerprint);
    std::fs::create_dir_all(&folder)
        .and_then(|()| std::fs::write(&path, []))
        .with_context(|| format!("cannot write {}", path.display()))?;
    drop_oldest(&folder, MAX_PROOFS);
    Ok(())
}

fn folder(project: &Project) -> PathBuf {
    project.last_replay_path().with_file_name("proofs")
}

/// Removes the oldest files above `most`. A file that cannot be removed stays.
fn drop_oldest(folder: &Path, most: usize) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.metadata().ok()?.modified().ok()?, entry.path()))
        })
        .collect();
    files.sort();
    for (_, path) in files.iter().take(files.len().saturating_sub(most)) {
        std::fs::remove_file(path).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::drop_oldest;

    #[test]
    fn the_proofs_are_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        for at in 0..5 {
            std::fs::write(tmp.path().join(at.to_string()), []).unwrap();
        }
        drop_oldest(tmp.path(), 3);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 3);
    }
}
