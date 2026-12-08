//! Disk full: when the journal or the spool cannot be written, record mode
//! stops writing them and says so once. `watch_disk` tries again every
//! `DISK_RETRY` on its own thread, so a request never waits on the disk.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use reproit_record::Operation;
use reproit_record::limits::DISK_RETRY;

use crate::buffer::Recorder;
use crate::journal::{self, Journal, Record};

/// A shorter retry interval, for tests. Values outside 100 ms to `DISK_RETRY` are ignored.
pub const ENV_RETRY: &str = "REPROIT_DISK_RETRY_MS";
const SHORTEST_RETRY: Duration = Duration::from_millis(100);
/// How often the journal gets the time of now: the error of a crash time.
const ALIVE_EVERY: Duration = Duration::from_millis(100);

pub fn retry_interval(setting: Option<&str>) -> Duration {
    let valid = |every: &Duration| (SHORTEST_RETRY..=DISK_RETRY).contains(every);
    let given = (setting.and_then(|text| text.parse().ok())).map(Duration::from_millis);
    given.filter(valid).unwrap_or(DISK_RETRY)
}

/// The directory that could not be written, while writing is stopped.
#[derive(Default)]
pub struct Disk(Mutex<Option<PathBuf>>);

impl Disk {
    pub fn stopped(&self) -> bool {
        self.lock().is_some()
    }

    /// Returns true, and prints the one warning, when this starts an episode.
    pub fn stop(&self, what: &str, dir: &Path, error: &std::io::Error) -> bool {
        let mut stopped = self.lock();
        if stopped.is_some() {
            return false;
        }
        *stopped = Some(dir.to_path_buf());
        let text = error.to_string().to_lowercase();
        let (cause, dir) = (text.split(" (os").next().unwrap_or_default(), dir.display());
        eprintln!(
            "reproit: cannot write the {what} in {dir} ({cause}): the journal and the spool \
             stop until it can be written again"
        );
        true
    }

    /// Returns true, and prints one line, when this ends an episode.
    pub fn resume(&self) -> bool {
        let Some(dir) = self.lock().take() else {
            return false;
        };
        let dir = dir.display();
        eprintln!("reproit: {dir} can be written again: the journal and the spool resume");
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<PathBuf>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Recorder {
    /// Starts the thread that writes the time of now to the journal every
    /// `ALIVE_EVERY` and runs `retry_disk` at the retry interval.
    pub fn watch_disk(&'static self) {
        let every = retry_interval(std::env::var(ENV_RETRY).ok().as_deref());
        let mut since = Duration::ZERO;
        let watch = move || loop {
            std::thread::sleep(ALIVE_EVERY);
            self.journal().inspect(|journal| journal.touch());
            self.write_pending();
            since += ALIVE_EVERY;
            if since >= every {
                since = Duration::ZERO;
                // A fault here must never end the app.
                let _ = std::panic::catch_unwind(AssertUnwindSafe(|| self.retry_disk()));
            }
        };
        let thread = std::thread::Builder::new().name("reproit-disk".into());
        if thread.spawn(watch).is_err() {
            eprintln!("reproit: the disk retry is off: no thread");
        }
    }

    /// A journal made after startup gets the startup operation first, because
    /// a crash capture needs it. A failure stops writing until `retry_disk`.
    pub(crate) fn open_journal(&self, startup: Option<&Operation>) {
        let Some((dir, meta, bytes, key)) = &self.journal_spec else {
            return;
        };
        let created = Journal::create(dir, meta, *bytes, key, self.uploader().seal());
        let stop = |error| self.uploader().disk().stop("journal", dir, &error);
        let Ok(journal) = created.map_err(stop) else {
            return;
        };
        if let Some(startup) = startup {
            self.journal_operation(&journal, startup);
            journal.end_startup();
        }
        let _ = self.journal.set(journal);
    }

    /// While writing is stopped, tries the journal and the spool again, and
    /// resumes when both can be written. Else it probes the spool, so a full
    /// disk turns `capturing()` false before a capture is lost (trial 26).
    pub fn retry_disk(&self) {
        let disk = self.uploader().disk();
        if !disk.stopped() {
            self.uploader().check_spool();
            return;
        }
        // A journal made while the startup operation runs would miss its begin record.
        let (running, startup) = self.startup();
        if running {
            return;
        }
        if self.journal().is_none() {
            self.open_journal(startup.as_ref());
        }
        let journaled = self.journal().is_some() || self.journal_spec.is_none();
        if journaled && self.uploader().probe_spool().is_ok() {
            disk.resume();
        }
    }

    /// Writes the records of a finished operation, redacted as record mode redacts them.
    fn journal_operation(&self, journal: &Journal, op: &Operation) {
        let (id, span) = (&op.id, op.span.as_ref());
        let write = |record: Record| {
            if let Ok(json) = serde_json::to_vec(&record) {
                self.write_redacted(journal, &json, false);
            }
        };
        write(Record::Begin {
            id: id.clone(),
            name: op.name.clone(),
            parent: op.parent.clone(),
            input: serde_json::to_value(&op.input).unwrap_or_default(),
            at_us: span.map(|span| span.start_us),
            unsampled: false,
        });
        for effect in &op.effects {
            let json = journal::effect_json(id, &effect.call, effect.result(), effect.at_us);
            self.write_effect(journal, json.as_deref(), &effect.call);
        }
        write(Record::End {
            id: id.clone(),
            status: op.outcome.status,
            error: op.outcome.error.clone(),
            at_us: span.map(|span| span.end_us),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reproit_record::{Body, Input, OperationId, Outcome, Revision};
    use serde_json::{Value, json};

    use super::*;
    use crate::buffer::RecordSettings;
    use crate::journal::Meta;
    use crate::redact::Redactor;
    use crate::sink::{SPOOL_RETRY, Store, Uploader};
    use crate::test_support::http_input;
    use crate::test_support::keys;

    fn id(text: &str) -> OperationId {
        OperationId::try_from(text.to_owned()).unwrap()
    }

    /// A recorder whose spool is in `spool`, with no journal.
    fn recorder(sink: &Path, spool: PathBuf) -> Recorder {
        let settings = RecordSettings {
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            fault: None,
        };
        let uploader = Uploader::start(
            Store::Local(sink.into()),
            spool,
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        Recorder::new(
            settings,
            Redactor::new(reproit_record::config::Redact::default()),
            uploader,
        )
    }

    /// A temporary directory with a regular file `blocked`, so that nothing
    /// can be created under it until the file is removed.
    fn blocked() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"").unwrap();
        (dir, blocked)
    }

    #[test]
    fn the_retry_interval_holds_its_bounds() {
        assert_eq!(retry_interval(None), DISK_RETRY);
        assert_eq!(retry_interval(Some("100")), SHORTEST_RETRY);
        assert_eq!(retry_interval(Some("99")), DISK_RETRY);
        assert_eq!(retry_interval(Some("30000")), DISK_RETRY);
        assert_eq!(retry_interval(Some("30001")), DISK_RETRY);
        assert_eq!(retry_interval(Some("2500")), Duration::from_millis(2_500));
        assert_eq!(retry_interval(Some("soon")), DISK_RETRY);
    }

    #[test]
    fn one_warning_and_one_resume_line_per_episode() {
        let (disk, dir) = (Disk::default(), Path::new("/app/.reproit/journal"));
        let full = std::io::Error::from_raw_os_error(28);
        assert!(!disk.resume());
        assert!(disk.stop("journal", dir, &full));
        assert!(!disk.stop("spool", dir, &full));
        assert!(disk.stopped());
        assert!(disk.resume());
        assert!(!disk.resume() && !disk.stopped());
        assert!(disk.stop("spool", dir, &full), "a new episode warns again");
    }

    #[test]
    fn a_journal_that_cannot_be_created_is_made_when_its_directory_returns() {
        let (dir, blocked) = blocked();
        let mut recorder = recorder(&dir.path().join("sink"), blocked.join("journal/spool"));
        let meta = Meta {
            revision: "abcdef0".into(),
            pid: 1,
            ..Meta::default()
        };
        let key = crate::journal::seal::JournalKey::random().unwrap();
        recorder.journal_spec = Some((blocked.join("journal"), meta, 16 << 20, key));
        recorder.open_journal(None);
        assert!(recorder.journal().is_none() && recorder.uploader().disk().stopped());
        let ok = Outcome::new(200, vec![], Body::Empty, None);
        recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
        // While the startup operation runs, no journal is made.
        std::fs::remove_file(&blocked).unwrap();
        recorder.retry_disk();
        assert!(recorder.journal().is_none());
        std::fs::write(&blocked, b"").unwrap();
        let clock = reproit_record::Call::Clock {
            source: "wall".into(),
        };
        recorder.effect(&id("startup"), clock, json!(1));
        recorder.end(&id("startup"), ok);
        // A failure is still captured: uploads do not need the disk.
        recorder.begin(
            id("r1"),
            "GET /a".into(),
            None,
            http_input("GET", "/a", Value::Null),
        );
        let failed = Outcome::new(500, vec![], Body::Empty, None);
        assert!(recorder.end(&id("r1"), failed).is_some());
        recorder.retry_disk();
        assert!(recorder.journal().is_none() && recorder.uploader().disk().stopped());
        std::fs::remove_file(&blocked).unwrap();
        recorder.retry_disk();
        assert!(!recorder.uploader().disk().stopped());
        recorder.begin(
            id("r2"),
            "GET /b".into(),
            None,
            http_input("GET", "/b", Value::Null),
        );
        let journal = recorder.journal().unwrap();
        let view = journal.view().unwrap();
        let recovered =
            journal::read(&view, Some(&recorder.journal_spec.as_ref().unwrap().3)).unwrap();
        assert_eq!(recovered.startup.unwrap().effects.len(), 1);
        let unfinished: Vec<_> = recovered
            .unfinished
            .iter()
            .map(|u| &u.operation.id)
            .collect();
        assert_eq!(unfinished, [&id("r2")]);
    }

    /// Trial 26: a full disk stops writing before a failed upload needs the
    /// spool, so `capturing()` is false before a capture is lost.
    #[test]
    fn the_retry_probes_the_spool_while_writing_runs() {
        let (dir, blocked) = blocked();
        let recorder = recorder(&dir.path().join("sink"), blocked.join("spool"));
        let disk = recorder.uploader().disk();
        recorder.retry_disk();
        assert!(disk.stopped());
        std::fs::remove_file(&blocked).unwrap();
        recorder.retry_disk();
        assert!(!disk.stopped());
        recorder.retry_disk();
        assert!(
            !disk.stopped(),
            "a spool that can be written keeps writing on"
        );
    }

    #[test]
    fn a_spool_that_cannot_be_written_drops_captures_until_it_returns() {
        let (dir, blocked) = blocked();
        let recorder = recorder(&dir.path().join("sink"), blocked.join("spool"));
        let (uploader, disk) = (recorder.uploader(), recorder.uploader().disk());
        // After a drain, each capture goes to the spool at once.
        uploader.drain(Duration::ZERO);
        let submit = |name: &str| uploader.submit(format!("captures/{name}.json"), b"{}", false);
        assert!(!submit("a"));
        assert!(disk.stopped());
        std::fs::remove_file(&blocked).unwrap();
        assert!(!submit("b"));
        assert!(!blocked.exists(), "no spool write while stopped");
        assert_eq!((uploader.dropped(), uploader.spooled()), (2, 0));
        recorder.retry_disk();
        assert!(!disk.stopped());
        assert!(submit("c"));
        assert_eq!(uploader.spooled(), 1);
    }
}
