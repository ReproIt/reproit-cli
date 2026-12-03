//! Wanted requests: a wrong result that no rule flagged. `reproit want
//! <request-id>` writes `wanted/<request-id>.json` to the sink. Each process
//! in record mode reads `wanted/` at a fixed interval. A process whose
//! journal still holds the finished request uploads it as a capture with its
//! prefix, and writes the capture ID back to the entry. So it works on any
//! sink, with no network access to the instances.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use reproit_record::CaptureId;
use reproit_record::limits::{DISK_RETRY, ID_CHARS, WANT_WAIT, WANTED_ENTRIES, WANTED_INTERVAL};
use serde::{Deserialize, Serialize};

use crate::buffer::{Recorder, now_ms};
use crate::journal;

/// A shorter interval for the wanted check and the disk retry, for tests.
/// Values outside 100 ms to `WANTED_INTERVAL` are ignored.
pub const ENV_INTERVAL: &str = "REPROIT_WANTED_INTERVAL_MS";
const SHORTEST_INTERVAL: Duration = Duration::from_millis(100);
/// Keys of answered or expired entries that a process remembers.
const REMEMBERED: usize = 16 * WANTED_ENTRIES;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub request_id: String,
    pub requested_at_ms: u64,
    /// The capture that answers the entry.
    #[serde(default)]
    pub capture: Option<CaptureId>,
}

/// The sink key of a request ID. The ID has 1 to 128 letters, digits, `-`,
/// `_`, or `.`, so it is a safe key, and its JSON form in the journal is the
/// same text.
pub fn key(request_id: &str) -> Result<String, String> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    let valid = (1..=ID_CHARS).contains(&request_id.len())
        && !request_id.starts_with('.')
        && request_id.bytes().all(allowed);
    if !valid {
        return Err(format!(
            "{request_id:?} is not a request ID: use 1 to {ID_CHARS} letters, digits, -, _, or ."
        ));
    }
    Ok(format!("wanted/{request_id}.json"))
}

/// `want` stopped waiting for an entry this old, so no process answers it.
pub fn expired(entry: &Entry, now_ms: u64) -> bool {
    let limit = u64::try_from(2 * WANT_WAIT.as_millis()).unwrap_or(u64::MAX);
    now_ms.saturating_sub(entry.requested_at_ms) > limit
}

/// The check interval: `WANTED_INTERVAL`, or a valid `ENV_INTERVAL` value.
pub fn interval(setting: Option<&str>) -> Duration {
    let valid = |every: &Duration| (SHORTEST_INTERVAL..=WANTED_INTERVAL).contains(every);
    let ms = setting.and_then(|text| text.parse().ok());
    let given = ms.map(Duration::from_millis).filter(valid);
    given.unwrap_or(WANTED_INTERVAL)
}

impl Recorder {
    /// Starts the thread that answers wanted requests, and at the same
    /// interval, at most `DISK_RETRY`, tries again to write a journal
    /// directory that could not be written (`retry_disk`). Both SDKs call it
    /// once in record mode.
    pub fn watch_wanted(&'static self) {
        let every = interval(std::env::var(ENV_INTERVAL).ok().as_deref());
        let watch = move || {
            let mut remembered = HashSet::new();
            loop {
                std::thread::sleep(every.min(DISK_RETRY));
                // A fault here must never end the app.
                let check = AssertUnwindSafe(|| {
                    self.retry_disk();
                    self.answer_wanted(&mut remembered)
                });
                let _ = std::panic::catch_unwind(check);
            }
        };
        let thread = std::thread::Builder::new().name("reproit-wanted".into());
        if thread.spawn(watch).is_err() {
            eprintln!("reproit: wanted requests are off: no thread");
        }
    }

    /// One check of `wanted/`. Answers each open entry whose request this
    /// process's journal holds, and returns how many it answered. A request
    /// that is not found may still be running, so it is checked again until
    /// the entry expires.
    pub fn answer_wanted(&self, remembered: &mut HashSet<String>) -> usize {
        let (Some(store), Some(journal)) = (&self.wanted_store, self.journal()) else {
            return 0;
        };
        let mut open = store.list("wanted/").unwrap_or_default();
        open.retain(|key| !remembered.contains(key));
        open.truncate(WANTED_ENTRIES);
        let mut entries = Vec::new();
        for key in open {
            let bytes = store.get(&key).ok().flatten().unwrap_or_default();
            let Ok(entry) = serde_json::from_slice::<Entry>(&bytes) else {
                continue;
            };
            if entry.capture.is_some() || expired(&entry, now_ms()) {
                remember(remembered, key);
                continue;
            }
            entries.push((key, entry));
        }
        if entries.is_empty() {
            return 0;
        }
        // One pass over the journal for all entries: each record must be
        // opened, which costs more than the search did on plain records.
        let ids: Vec<String> = entries.iter().map(|(_, e)| e.request_id.clone()).collect();
        let view = journal.view().ok();
        let view = view.as_deref().unwrap_or_default();
        let mut found = journal::find_requests(view, journal.key(), &ids, self);
        let mut answered = 0;
        for (key, mut entry) in entries {
            let at = found.iter().position(|(id, _)| *id == entry.request_id);
            let capture = at.map(|at| found.swap_remove(at).1);
            let Some(id) = capture.and_then(|capture| self.submit(capture)) else {
                continue;
            };
            entry.capture = Some(id);
            let json = serde_json::to_vec(&entry).unwrap_or_default();
            answered += usize::from(store.put(&key, &json).is_ok());
            remember(remembered, key);
        }
        answered
    }
}

fn remember(remembered: &mut HashSet<String>, key: String) {
    if remembered.len() >= REMEMBERED {
        remembered.clear();
    }
    remembered.insert(key);
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use reproit_record::{Body, Input, Label, OperationId, Outcome, Revision};
    use serde_json::json;

    use super::*;
    use crate::buffer::RecordSettings;
    use crate::journal::{Journal, Meta};
    use crate::redact::Redactor;
    use crate::sink::{SPOOL_RETRY, Store, Uploader};
    use crate::test_support::http_input;
    use crate::test_support::{keys, opened};

    fn id(text: &str) -> OperationId {
        OperationId::try_from(text.to_owned()).unwrap()
    }

    /// A recorder with a journal and a `dir` sink, after startup and three
    /// requests: `req-1`, `req-2`, and `req-3`.
    fn recorded(dir: &std::path::Path) -> Recorder {
        let settings = RecordSettings {
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            fault: None,
        };
        let sink = dir.join("sink");
        let uploader = Uploader::start(
            Store::Local(sink.clone()),
            dir.join("spool"),
            SPOOL_RETRY,
            false,
            Some(keys().0.clone()),
        );
        let mut recorder = Recorder::new(
            settings,
            Redactor::new(reproit_record::config::Redact::default()),
            uploader,
        );
        let meta = Meta {
            revision: "abcdef0".into(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            pid: 1,
            started_at_ms: 1,
            memory_limit_bytes: None,
        };
        let key = crate::journal::seal::JournalKey::random().unwrap();
        let journal = Journal::create(&dir.join("journal"), &meta, 32 << 20, &key, None).unwrap();
        recorder.journal = OnceLock::from(journal);
        recorder.wanted_store = Some(Store::Local(sink));
        let ok = || Outcome::new(200, vec![], Body::Empty, None);
        recorder.begin(id("startup"), "startup".into(), None, Input::Startup {});
        recorder.end(&id("startup"), ok());
        for index in 1..=3 {
            let mut input = http_input("GET", "/balance", serde_json::Value::Null);
            if let Input::Http { headers, .. } = &mut input {
                headers.push(("x-request-id".into(), format!("req-{index}")));
            }
            let operation = id(&format!("h{index}"));
            recorder.begin(operation.clone(), "GET /balance".into(), None, input);
            recorder.end(&operation, ok());
        }
        recorder
    }

    fn want(store: &Store, request_id: &str, requested_at_ms: u64) -> String {
        let key = key(request_id).unwrap();
        let entry = Entry {
            request_id: request_id.into(),
            requested_at_ms,
            capture: None,
        };
        store
            .put(&key, &serde_json::to_vec(&entry).unwrap())
            .unwrap();
        key
    }

    #[test]
    fn a_wanted_request_in_the_journal_is_uploaded_and_answered() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = recorded(dir.path());
        let store = Store::Local(dir.path().join("sink"));
        let wanted = want(&store, "req-2", now_ms());
        let unknown = want(&store, "req-9", now_ms());
        let old = want(&store, "req-1", 0);
        let mut remembered = HashSet::new();
        assert_eq!(recorder.answer_wanted(&mut remembered), 1);
        let entry: Entry = serde_json::from_slice(&store.get(&wanted).unwrap().unwrap()).unwrap();
        let capture_id = entry.capture.expect("the entry is answered");
        recorder.uploader().drain(Duration::from_secs(5));
        let key = format!("captures/{capture_id}.json");
        let capture = opened(&store.get(&key).unwrap().unwrap());
        assert!(capture.wanted);
        assert_eq!(capture.label, Label::Success);
        assert_eq!(capture.target.id.as_str(), "h2");
        assert_eq!(capture.prefix.len(), 1, "h1 ran before it");
        assert_eq!(capture.request_id.as_deref(), Some("req-2"));
        // The unknown request stays open, the expired one is not answered.
        assert!(remembered.contains(&old) && !remembered.contains(&unknown));
        let unknown: Entry =
            serde_json::from_slice(&store.get(&unknown).unwrap().unwrap()).unwrap();
        assert!(unknown.capture.is_none());
        assert_eq!(recorder.answer_wanted(&mut remembered), 0);
    }

    #[test]
    fn request_ids_hold_their_bounds() {
        assert_eq!(key("req-1").unwrap(), "wanted/req-1.json");
        assert!(key(&"a".repeat(ID_CHARS)).is_ok());
        assert!(key(&"a".repeat(ID_CHARS + 1)).is_err());
        for bad in ["", ".", "..", "a/b", "a b", "a\"b"] {
            assert!(key(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn entries_expire_after_twice_the_want_wait() {
        let limit = u64::try_from(2 * WANT_WAIT.as_millis()).unwrap();
        let entry = |at| Entry {
            request_id: "r".into(),
            requested_at_ms: at,
            capture: None,
        };
        assert!(!expired(&entry(1_000), 1_000 + limit));
        assert!(expired(&entry(1_000), 1_001 + limit));
        assert!(
            !expired(&entry(5_000), 1_000),
            "a clock behind is not expired"
        );
        assert_eq!(json!(entry(1))["capture"], json!(null));
    }

    #[test]
    fn the_check_interval_holds_its_bounds() {
        assert_eq!(interval(None), WANTED_INTERVAL);
        assert_eq!(interval(Some("100")), SHORTEST_INTERVAL);
        assert_eq!(interval(Some("99")), WANTED_INTERVAL);
        assert_eq!(interval(Some("30000")), WANTED_INTERVAL);
        assert_eq!(interval(Some("30001")), WANTED_INTERVAL);
        assert_eq!(interval(Some("2500")), Duration::from_millis(2_500));
        assert_eq!(interval(Some("soon")), WANTED_INTERVAL);
    }
}
