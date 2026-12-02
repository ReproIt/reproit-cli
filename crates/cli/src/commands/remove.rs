//! `reproit remove`: deletes a kept check, a raw capture in the sink, or
//! both. Removing a kept check needs a reason, which the user puts in the
//! commit. Removing a raw capture also serves deletion on request.
//!
//! `--subject` removes every capture that holds one person: it masks the
//! value with the deployment key and reads the `subjects/<hex>/` index that
//! the uploader writes. Erasure also removes captures of open triage groups.

use std::process::ExitCode;

use reproit_engine::redact::{Redactor, deployment_key, mask_hex};
use reproit_record::limits::SUBJECT_CAPTURES;
use serde::Serialize;

use crate::commands::print;
use crate::config::Project;
use crate::error::CliError;

#[derive(clap::Args, Debug, serde::Deserialize)]
pub struct Args {
    /// A capture or kept check ID.
    #[arg(required_unless_present = "subject", conflicts_with = "subject")]
    pub id: Option<String>,
    /// Why a kept check goes. Required for a kept check.
    #[arg(long)]
    pub reason: Option<String>,
    /// Remove every capture and kept check that holds this value, for
    /// example an email. Needs `REPROIT_REDACT_KEY`, the key the app records
    /// with.
    #[arg(long)]
    #[serde(default)]
    pub subject: Option<String>,
    /// With --subject: only list what would be removed.
    #[arg(long, requires = "subject")]
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
pub struct SubjectReport {
    pub dry_run: bool,
    /// `captures/<id>.json`, `triaged/<id>.json`, or `reproit/kept/<id>.json`.
    pub removed: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct RemoveReport {
    pub id: String,
    pub kept: bool,
    pub capture: bool,
    pub reason: Option<String>,
}

pub fn run(args: &Args, json: bool) -> Result<ExitCode, CliError> {
    let project = Project::find()?;
    if let Some(subject) = &args.subject {
        let missing = "set REPROIT_REDACT_KEY to the key the app records with";
        let key = deployment_key().map_err(CliError::Usage)?;
        let key = key.ok_or(CliError::Usage(missing.into()))?;
        let redactor = Redactor::with_key(project.config.redact.clone(), Some(key));
        let report = remove_subject(
            &project,
            &redactor,
            subject,
            args.dry_run,
            SUBJECT_CAPTURES,
            &mut crate::sink::Keys::default(),
        )?;
        return Ok(print(json, &report, |report| {
            let verb = if report.dry_run {
                "would remove"
            } else {
                "removed"
            };
            report
                .removed
                .iter()
                .for_each(|key| println!("{verb} {key}"));
            println!(
                "{verb} {} captures that hold the subject",
                report.removed.len()
            );
        }));
    }
    let report = remove_one(&project, args)?;
    Ok(print(json, &report, |report| {
        if report.kept {
            let reason = report.reason.as_deref().unwrap_or("");
            println!("removed kept check {} ({reason})", report.id);
        }
        if report.capture {
            println!("removed capture {} from the sink", report.id);
        }
    }))
}

pub fn remove_one(project: &Project, args: &Args) -> Result<RemoveReport, CliError> {
    let id = args
        .id
        .as_deref()
        .ok_or_else(|| CliError::Usage("give a capture ID".into()))?;
    let reason = args.reason.as_deref();
    reproit_record::CaptureId::try_from(id.to_owned()).map_err(CliError::Usage)?;
    let kept_path = project.kept_path(id);
    let kept = kept_path.is_file();
    if kept && reason.is_none_or(|r| r.trim().is_empty()) {
        let message = format!("{id} is a kept check: give --reason");
        return Err(CliError::Usage(message));
    }
    let store = project.store()?;
    let stored = crate::sink::stored_key(&store, id)?;
    if !kept && stored.is_none() {
        return Err(crate::sink::not_found(id));
    }
    if kept {
        std::fs::remove_file(&kept_path).map_err(|e| CliError::io(kept_path.display(), &e))?;
    }
    if let Some((key, bytes)) = &stored {
        let plain = crate::sink::Keys::default().open(bytes, key)?;
        crate::sink::delete_capture(&store, key, &plain)?;
    }
    Ok(RemoveReport {
        id: id.to_owned(),
        kept,
        capture: stored.is_some(),
        reason: reason.map(str::to_owned),
    })
}

/// Removes the captures that the index lists for the mask of `value`, the
/// kept checks that hold the mask, and the index. It refuses more than
/// `limit` captures before it deletes anything.
pub fn remove_subject(
    project: &Project,
    redactor: &Redactor,
    value: &str,
    dry_run: bool,
    limit: usize,
    sealed: &mut crate::sink::Keys,
) -> Result<SubjectReport, CliError> {
    let mask = (!value.trim().is_empty()).then(|| redactor.mask(value));
    let hex = mask.as_deref().and_then(mask_hex).map(str::to_owned);
    let hex = hex.ok_or_else(|| CliError::Usage("--subject is empty".into()))?;
    let store = project.store()?;
    let index = store.list(&format!("subjects/{hex}/"))?;
    if index.len() > limit {
        let message = format!("{} captures hold the subject, above {limit}", index.len());
        return Err(CliError::Usage(message));
    }
    let mut removed = Vec::new();
    for entry in index {
        let id = entry
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".json"));
        // A capture that expired or was removed leaves its index entry.
        if let Some((key, bytes)) = crate::sink::stored_key(&store, id.unwrap_or_default())? {
            if !dry_run {
                let plain = sealed.open(&bytes, &key)?;
                crate::sink::delete_capture(&store, &key, &plain)?;
            }
            removed.push(key);
        }
        if !dry_run {
            store.delete(&entry)?;
        }
    }
    let needle = format!("redacted-{hex}");
    for path in crate::sink::kept_paths(project)? {
        let text = std::fs::read_to_string(&path).map_err(|e| CliError::io(path.display(), &e))?;
        if text.contains(&needle) {
            if !dry_run {
                std::fs::remove_file(&path).map_err(|e| CliError::io(path.display(), &e))?;
            }
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            removed.push(format!("reproit/kept/{file}"));
        }
    }
    Ok(SubjectReport { dry_run, removed })
}

#[cfg(test)]
mod tests {
    use reproit_engine::redact::checked_key;
    use reproit_engine::sink::subject_key;
    use reproit_record::{Capture, decode_capture, encode_capture};

    use super::*;

    fn capture(id: &str, subjects: &[&str]) -> Vec<u8> {
        let kept = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/todo-axum/reproit/kept");
        let path = std::fs::read_dir(kept)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut capture: Capture = decode_capture(&std::fs::read(path).unwrap()).unwrap();
        capture.id = id.to_owned().try_into().unwrap();
        capture.subjects = subjects.iter().map(|s| (*s).to_owned()).collect();
        let seal = reproit_engine::sink::seal::Seal::parse(&KEYS.0).unwrap();
        seal.seal(&encode_capture(&capture).unwrap()).unwrap()
    }

    /// A key pair made at run time, so no private key is committed.
    static KEYS: std::sync::LazyLock<(String, String)> =
        std::sync::LazyLock::new(reproit_engine::sink::seal::generate);

    fn keys() -> crate::sink::Keys {
        let opener = reproit_engine::sink::seal::Opener::parse(Some(&KEYS.1)).unwrap();
        crate::sink::Keys(Some(opener))
    }

    #[test]
    fn remove_subject_deletes_at_most_its_limit_and_refuses_more_first() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("reproit.toml");
        std::fs::write(&toml, "[app]\nstart = \"x\"\n").unwrap();
        let config = reproit_record::config::Config::load(&toml).unwrap();
        let project = Project {
            root: dir.path().to_path_buf(),
            config,
        };
        let redactor = Redactor::with_key(
            reproit_record::config::Redact::default(),
            checked_key(&[5; 32]).unwrap(),
        );
        let ann = redactor.mask("ann@corp.io");
        let hex = mask_hex(&ann).unwrap();
        let other = "0".repeat(32);
        let store = project.store().unwrap();
        for (key, id, subjects) in [
            ("captures/a.json", "a", vec![hex, &other]),
            ("triaged/b.json", "b", vec![hex]),
        ] {
            let mut sorted = subjects.clone();
            sorted.sort_unstable();
            store.put(key, &capture(id, &sorted)).unwrap();
            for subject in subjects {
                store.put(&subject_key(subject, id), b"").unwrap();
            }
        }
        store
            .put("captures/c.json", &capture("c", &[&other]))
            .unwrap();
        store.put(&subject_key(&other, "c"), b"").unwrap();
        std::fs::create_dir_all(project.kept_dir()).unwrap();
        std::fs::write(project.kept_path("k"), format!("{{\"email\": \"{ann}\"}}")).unwrap();
        let refused = remove_subject(&project, &redactor, "ann@corp.io", false, 1, &mut keys());
        assert!(matches!(refused, Err(CliError::Usage(m)) if m.contains("2 captures")));
        assert_eq!(
            store.list("captures/").unwrap().len(),
            2,
            "nothing is deleted"
        );
        let report =
            remove_subject(&project, &redactor, "ANN@corp.io", false, 2, &mut keys()).unwrap();
        assert_eq!(
            report.removed,
            ["captures/a.json", "triaged/b.json", "reproit/kept/k.json"]
        );
        assert_eq!(store.list("captures/").unwrap(), ["captures/c.json"]);
        assert_eq!(store.list("triaged/").unwrap(), Vec::<String>::new());
        assert_eq!(
            store.list(&format!("subjects/{hex}/")).unwrap(),
            Vec::<String>::new()
        );
        let others = store.list(&format!("subjects/{other}/")).unwrap();
        assert_eq!(
            others,
            [subject_key(&other, "c")],
            "the other subject loses a only"
        );
        assert!(remove_subject(&project, &redactor, " ", false, 2, &mut keys()).is_err());
    }
}
