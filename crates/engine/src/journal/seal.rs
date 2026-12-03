//! Sealed journal records (decision 176). A journal holds the inputs and
//! results of recent operations, so it is encrypted at rest. The key is made
//! per supervisor process, given to the app in `REPROIT_JOURNAL_KEY`, and
//! never written to disk. Without a supervisor, each process makes its own
//! key.
//!
//! Each journal has a random salt in its header. The record key is the
//! HMAC-SHA256 of the salt under the journal key, so two journals with one
//! key never share a record key. Each record is AES-256-GCM with a nonce
//! from a counter: one writer appends under a lock, so a nonce is never used
//! twice with one record key. AES-256-GCM sealed a 221-byte record in 208 ns
//! and ChaCha20-Poly1305 in 344 ns (M1 Ultra, aws-lc), because the CPUs we
//! support have AES instructions. The header also holds a check value, so a
//! reader with another key knows at once that it cannot read the journal.
//!
//! The header also holds the record key sealed to `[sink] public_key`. When
//! the journal key is gone (no supervisor, or the whole container was
//! killed), the next start uploads the sealed records with that sealed key,
//! and only the holder of the private key opens them (`sealed_crash`). Each
//! record's frame (`frame`) stays in clear, and it is the associated data of
//! the seal, so a changed frame does not open.

use std::borrow::Cow;

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use super::frame;
use crate::sink::seal::{Opener as PrivateKey, Seal};

/// The variable that gives the supervisor's key to the app.
pub const ENV_KEY: &str = "REPROIT_JOURNAL_KEY";
pub const SALT_BYTES: usize = 16;
pub const CHECK_BYTES: usize = 16;
const KEY_BYTES: usize = 32;
const SEQ_BYTES: usize = 8;
const TAG_BYTES: usize = 16;
/// The bytes a sealed record adds to its JSON and its frame: the counter
/// and the tag.
pub const OVERHEAD: usize = SEQ_BYTES + TAG_BYTES;
/// The hex digits of the token of an operation ID that the SDK did not make.
const TOKEN_HEX: usize = 16;

/// The secret that opens the journals of one supervisor.
#[derive(Clone)]
pub struct JournalKey([u8; KEY_BYTES]);

/// What a new journal's header holds, and the key its writer seals with.
pub(crate) struct NewJournal {
    pub salt: [u8; SALT_BYTES],
    pub check: [u8; CHECK_BYTES],
    pub key: RecordKey,
    /// The record key sealed to `[sink] public_key`, when it is set.
    pub wrapped: Option<Vec<u8>>,
}

impl JournalKey {
    /// A new key from the OS random source.
    pub fn random() -> std::io::Result<JournalKey> {
        let mut key = [0_u8; KEY_BYTES];
        getrandom::fill(&mut key).map_err(|error| {
            std::io::Error::other(format!("no OS randomness for the journal key: {error}"))
        })?;
        Ok(JournalKey(key))
    }

    /// The key that `reproit run` gave in `REPROIT_JOURNAL_KEY`, else a new
    /// random key for this process. The second value is a warning for a
    /// value that is not a key.
    pub fn from_environment() -> (std::io::Result<JournalKey>, Option<String>) {
        let Some(value) = std::env::var_os(ENV_KEY) else {
            return (JournalKey::random(), None);
        };
        if let Some(key) = value.to_str().and_then(JournalKey::parse) {
            return (Ok(key), None);
        }
        let warning = format!(
            "reproit: {ENV_KEY} is not 64 hex digits. The journal uses a random key, so only \
             this process can read it"
        );
        (JournalKey::random(), Some(warning))
    }

    pub fn parse(hex_text: &str) -> Option<JournalKey> {
        let bytes = hex::decode(hex_text).ok()?;
        Some(JournalKey(bytes.try_into().ok()?))
    }

    /// The key as the value of `REPROIT_JOURNAL_KEY`.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// The record key of the journal with this salt, and its check value.
    fn derive(&self, salt: &[u8]) -> Option<(RecordKey, [u8; CHECK_BYTES])> {
        let record = hmac(&self.0, &[b"reproit journal record key".as_slice(), salt]);
        let check = hmac(&record, &[b"reproit journal check".as_slice()]);
        let mut first = [0_u8; CHECK_BYTES];
        first.copy_from_slice(&check[..CHECK_BYTES]);
        Some((RecordKey::from_raw(record)?, first))
    }

    /// A new salt, the record key, its check value, and the record key
    /// sealed to `seal`, for a new journal.
    pub(crate) fn new_journal(&self, seal: Option<&Seal>) -> std::io::Result<NewJournal> {
        let mut salt = [0_u8; SALT_BYTES];
        getrandom::fill(&mut salt).map_err(|error| std::io::Error::other(error.to_string()))?;
        let (key, check) = self
            .derive(&salt)
            .ok_or_else(|| std::io::Error::other("the journal key is not usable"))?;
        let wrapped = seal.map(|seal| seal.seal(&key.raw)).transpose();
        let wrapped = wrapped.map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(NewJournal {
            salt,
            check,
            key,
            wrapped,
        })
    }

    /// The record key, when this key made the journal with `salt` and `check`.
    pub(crate) fn opens(&self, salt: &[u8], check: &[u8]) -> Option<RecordKey> {
        let (key, expected) = self.derive(salt)?;
        // The check is not secret: it only names the key.
        (expected.as_slice() == check).then_some(key)
    }
}

impl std::fmt::Debug for JournalKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JournalKey(..)")
    }
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; KEY_BYTES] {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes any key");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

fn nonce(seq: u64) -> Nonce {
    let mut bytes = [0_u8; NONCE_LEN];
    bytes[NONCE_LEN - SEQ_BYTES..].copy_from_slice(&seq.to_le_bytes());
    Nonce::assume_unique_for_key(bytes)
}

/// The key of the records of one journal.
pub(crate) struct RecordKey {
    aead: LessSafeKey,
    raw: [u8; KEY_BYTES],
}

impl RecordKey {
    fn from_raw(raw: [u8; KEY_BYTES]) -> Option<RecordKey> {
        let unbound = UnboundKey::new(&AES_256_GCM, &raw).ok()?;
        Some(RecordKey {
            aead: LessSafeKey::new(unbound),
            raw,
        })
    }

    /// The record key that `wrapped` holds, opened with the project private
    /// key.
    pub(crate) fn unwrap(wrapped: &[u8], private: &PrivateKey) -> Result<RecordKey, String> {
        let damaged = || "the record key of the crash is damaged".to_owned();
        let raw = private.open(wrapped).map_err(|error| error.to_string())?;
        let raw: [u8; KEY_BYTES] = raw.try_into().map_err(|_| damaged())?;
        RecordKey::from_raw(raw).ok_or_else(damaged)
    }

    /// The clear name of an operation in the frame of its records. An ID
    /// that the SDK made is a counter path (`h12/t3`), so it is kept. Any
    /// other ID (a job ID from a queue message) can hold data of the app, so
    /// it is replaced with a keyed digest that is the same for each of its
    /// records.
    pub(crate) fn token<'a>(&self, id: &'a str) -> Cow<'a, str> {
        if frame::generated_id(id) {
            return Cow::Borrowed(id);
        }
        let parts = [b"reproit journal operation".as_slice(), id.as_bytes()];
        let digest = hex::encode(hmac(&self.raw, &parts));
        Cow::Owned(format!("#{}", &digest[..TOKEN_HEX]))
    }

    /// Seals `record` in place: `record` is the frame (`frame_len` bytes),
    /// the counter, the JSON, then room for the tag. The frame is the
    /// associated data. Returns false when sealing fails.
    pub(crate) fn seal(&self, seq: u64, frame_len: usize, record: &mut [u8]) -> bool {
        let Some(json_end) = record.len().checked_sub(TAG_BYTES) else {
            return false;
        };
        if json_end < frame_len + SEQ_BYTES {
            return false;
        }
        let (frame, rest) = record.split_at_mut(frame_len);
        rest[..SEQ_BYTES].copy_from_slice(&seq.to_le_bytes());
        let (body, tag_slot) = rest.split_at_mut(json_end - frame_len);
        let sealed = self.aead.seal_in_place_separate_tag(
            nonce(seq),
            Aad::from(&*frame),
            &mut body[SEQ_BYTES..],
        );
        let Ok(tag) = sealed else {
            return false;
        };
        tag_slot.copy_from_slice(tag.as_ref());
        true
    }

    /// The JSON of a sealed record, or `None` when it does not open: a torn
    /// or damaged record, or a changed frame.
    pub(crate) fn open(&self, record: &[u8]) -> Option<Vec<u8>> {
        let (_, frame_len) = frame::split(record)?;
        let (frame, sealed) = record.split_at(frame_len);
        if sealed.len() < OVERHEAD {
            return None;
        }
        let seq = u64::from_le_bytes(sealed[..SEQ_BYTES].try_into().ok()?);
        let mut body = sealed[SEQ_BYTES..].to_vec();
        let plain = (self.aead).open_in_place(nonce(seq), Aad::from(frame), &mut body);
        let len = plain.ok()?.len();
        body.truncate(len);
        Some(body)
    }
}

/// How the records of one journal are read.
pub(crate) enum Opener {
    /// A journal from before decision 176, with plain JSON records.
    Plain,
    Sealed(RecordKey),
}

impl Opener {
    pub(crate) fn open<'a>(&self, record: &'a [u8]) -> Option<Cow<'a, [u8]>> {
        match self {
            Opener::Plain => Some(Cow::Borrowed(record)),
            Opener::Sealed(key) => key.open(record).map(Cow::Owned),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record as the writer seals it: its frame, the counter, the JSON,
    /// and room for the tag.
    fn sealed(key: &RecordKey, seq: u64, token: &str, json: &[u8]) -> Vec<u8> {
        let mut record = Vec::new();
        frame::write(&mut record, frame::Kind::Begin, token, &[[5; 16]]);
        let frame_len = record.len();
        record.resize(frame_len + SEQ_BYTES, 0);
        record.extend_from_slice(json);
        record.resize(record.len() + TAG_BYTES, 0);
        assert!(key.seal(seq, frame_len, &mut record));
        record
    }

    #[test]
    fn a_record_opens_only_with_its_journal_key() {
        let key = JournalKey::random().unwrap();
        let new = key.new_journal(None).unwrap();
        assert!(new.wrapped.is_none(), "no public key, no sealed record key");
        let json = br#"{"t":"begin","name":"POST /login"}"#;
        let record = sealed(&new.key, 41, "h1", json);
        assert!(memchr::memmem::find(&record, b"POST").is_none(), "sealed");
        let opened = key.opens(&new.salt, &new.check).unwrap().open(&record);
        assert_eq!(opened.unwrap(), json);
        // Another key, another salt, or a changed byte does not open it.
        let other = JournalKey::random().unwrap();
        assert!(other.opens(&new.salt, &new.check).is_none());
        let other_salt = key.new_journal(None).unwrap().salt;
        assert!(key.opens(&other_salt, &new.check).is_none());
        let frame_len = frame::split(&record).unwrap().1;
        for (at, what) in [
            (frame_len + SEQ_BYTES + 3, "the JSON"),
            (frame_len, "the counter, which is the nonce"),
            (2, "the token in the frame"),
            (0, "the kind in the frame"),
        ] {
            let mut changed = record.clone();
            changed[at] ^= 1;
            assert!(new.key.open(&changed).is_none(), "{what}");
        }
        assert!(new.key.open(&record[..frame_len + OVERHEAD - 1]).is_none());
    }

    /// The next start has no journal key. The project private key opens the
    /// record key that the header holds, and nothing else does.
    #[test]
    fn the_sealed_record_key_opens_only_with_the_project_private_key() {
        let (public, private) = crate::test_support::keys();
        let key = JournalKey::random().unwrap();
        let new = key.new_journal(Some(public)).unwrap();
        let wrapped = new.wrapped.unwrap();
        assert!(wrapped.len() + 4 <= super::super::HEADER_BYTES - super::super::WRAPPED_AT);
        let record = sealed(&new.key, 7, "h2", b"{}");
        let unwrapped = RecordKey::unwrap(&wrapped, private).unwrap();
        assert_eq!(unwrapped.open(&record).unwrap(), b"{}");
        let other = PrivateKey::parse(Some(&crate::sink::seal::generate().1)).unwrap();
        assert!(RecordKey::unwrap(&wrapped, &other).is_err());
    }

    /// An ID from a queue message can hold data of the app. Its token is a
    /// keyed digest, the same for each of its records.
    #[test]
    fn only_counter_ids_are_kept_in_clear() {
        let new = JournalKey::random().unwrap().new_journal(None).unwrap();
        assert_eq!(new.key.token("h12/t3"), "h12/t3");
        let token = new.key.token("order-555-0100");
        assert!(token.starts_with('#') && token.len() == 1 + TOKEN_HEX);
        assert!(!token.contains("555"));
        assert_eq!(new.key.token("order-555-0100"), token);
        let other = JournalKey::random().unwrap().new_journal(None).unwrap();
        assert_ne!(other.key.token("order-555-0100"), token);
    }
    #[test]
    fn a_key_round_trips_through_its_variable_text_and_rejects_other_text() {
        let key = JournalKey::random().unwrap();
        let text = key.to_hex();
        assert_eq!(text.len(), 64);
        assert_eq!(JournalKey::parse(&text).unwrap().0, key.0);
        for bad in [
            "",
            "00",
            &text[..62],
            &format!("{text}00"),
            &text.replace('a', "g"),
        ] {
            if bad != text {
                assert!(JournalKey::parse(bad).is_none(), "{bad}");
            }
        }
        assert_eq!(format!("{key:?}"), "JournalKey(..)");
    }

    use std::path::Path;

    use reproit_record::{Input, OperationId};

    use crate::journal::{
        HEADER_BYTES, Journal, META_AT, Meta, PLAIN_MAGIC, Record, Unreadable, find_requests, read,
        scan, scan_with, sealed_crash,
    };
    use crate::test_support::http_input;

    fn journal(dir: &Path, key: &JournalKey) -> Journal {
        let meta = Meta {
            revision: "abcdef0".into(),
            pid: 3,
            ..Meta::default()
        };
        Journal::create(dir, &meta, 8 << 20, key, None).unwrap()
    }

    fn begin(id: &str, request_id: &str) -> Vec<u8> {
        let mut input = http_input("POST", "/gift", serde_json::json!({"note": "Carol"}));
        if id == "startup" {
            input = Input::Startup {};
        }
        if let Input::Http { headers, .. } = &mut input {
            headers.push(("x-request-id".into(), request_id.into()));
        }
        let record = Record::Begin {
            id: OperationId::try_from(id.to_owned()).unwrap(),
            name: "POST /gift".into(),
            parent: None,
            input: serde_json::to_value(input).unwrap(),
            at_us: None,
            unsampled: false,
        };
        serde_json::to_vec(&record).unwrap()
    }

    fn end(id: &str) -> Vec<u8> {
        format!(r#"{{"t":"end","id":"{id}","status":200,"error":null}}"#).into_bytes()
    }

    fn recorder(dir: &Path) -> crate::buffer::Recorder {
        use crate::sink::{SPOOL_RETRY, Store, Uploader};
        let settings = crate::buffer::RecordSettings {
            revision: reproit_record::Revision::try_from("1234567".to_owned()).unwrap(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            fault: None,
        };
        let sink = Store::Local(dir.join("sink"));
        let seal = Some(crate::test_support::keys().0.clone());
        let uploader = Uploader::start(sink, dir.join("spool"), SPOOL_RETRY, false, seal);
        let redactor = crate::redact::Redactor::new(reproit_record::config::Redact::default());
        crate::buffer::Recorder::new(settings, redactor, uploader)
    }

    fn only_file(dir: &Path) -> std::path::PathBuf {
        std::fs::read_dir(dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    }

    /// Trial 9 found the journal in plain JSON. The file now shows no
    /// record, and only its key opens it.
    #[test]
    fn a_journal_on_disk_is_sealed_and_opens_only_with_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = JournalKey::random().unwrap();
        let journal = journal(dir.path(), &key);
        journal.write_json(&begin("startup", "s"));
        journal.write_json(&end("startup"));
        journal.end_startup();
        journal.write_json(&begin("h1", "req-1"));
        let bytes = std::fs::read(only_file(dir.path())).unwrap();
        for plain in ["POST /gift", "Carol", "req-1", "\"t\":"] {
            assert!(
                memchr::memmem::find(&bytes, plain.as_bytes()).is_none(),
                "{plain}"
            );
        }
        let recovered = read(&bytes, Some(&key)).unwrap();
        assert!(recovered.startup.is_some());
        assert_eq!(recovered.unfinished.len(), 1);
        let other = JournalKey::random().unwrap();
        assert!(matches!(
            read(&bytes, Some(&other)),
            Err(Unreadable::OtherKey)
        ));
        assert!(matches!(read(&bytes, None), Err(Unreadable::OtherKey)));
    }

    /// Without `[sink] public_key` no one can open the journal once its key
    /// is gone: it is deleted at once, with one log line.
    #[test]
    fn an_ended_journal_with_another_key_and_no_sealed_record_key_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        drop(journal(dir.path(), &JournalKey::random().unwrap()));
        let other = JournalKey::random().unwrap();
        let path = only_file(dir.path());
        assert_eq!(scan(dir.path(), false, Some(&other)).len(), 0);
        assert!(path.exists(), "a live scan never deletes");
        let mut asked = 0;
        let found = scan_with(dir.path(), true, Some(&other), &mut |bytes| {
            asked += 1;
            sealed_crash::objects(bytes, &recorder(&dir.path().join("r"))).is_some()
        });
        assert_eq!((found.len(), asked), (0, 1));
        assert!(!path.exists(), "no key can open it any more");
    }

    /// A journal written before decision 176 still gives its crashes.
    #[test]
    fn a_plain_journal_from_before_sealing_is_still_read() {
        let mut bytes = vec![0_u8; 8 << 20];
        bytes[..8].copy_from_slice(PLAIN_MAGIC);
        let meta = br#"{"revision":"abcdef0","runtime":"","sdk_version":"","pid":1,"started_at_ms":1,"memory_limit_bytes":null}"#;
        bytes[META_AT..META_AT + 4]
            .copy_from_slice(&u32::try_from(meta.len()).unwrap().to_le_bytes());
        bytes[META_AT + 4..META_AT + 4 + meta.len()].copy_from_slice(meta);
        let mut at = HEADER_BYTES;
        for record in [begin("startup", "s"), end("startup"), begin("h1", "r")] {
            bytes[at..at + 4].copy_from_slice(&u32::try_from(record.len()).unwrap().to_le_bytes());
            bytes[at + 4..at + 4 + record.len()].copy_from_slice(&record);
            at += 4 + record.len();
        }
        let recovered = read(&bytes, None).unwrap();
        assert!(recovered.startup.is_some());
        assert_eq!(recovered.unfinished.len(), 1);
    }

    /// `want` looks for every open entry in one pass, because each pass
    /// must open every record.
    #[test]
    fn one_pass_finds_every_wanted_request_in_a_sealed_journal() {
        let dir = tempfile::tempdir().unwrap();
        let key = JournalKey::random().unwrap();
        let journal = journal(dir.path(), &key);
        journal.write_json(&begin("startup", "s"));
        journal.write_json(&end("startup"));
        journal.end_startup();
        for index in 1..=3 {
            journal.write_json(&begin(&format!("h{index}"), &format!("req-{index}")));
            journal.write_json(&end(&format!("h{index}")));
        }
        let bytes = std::fs::read(only_file(dir.path())).unwrap();
        let recorder = recorder(&dir.path().join("r"));
        let ids = ["req-3", "req-1", "req-9"].map(str::to_owned);
        let found = find_requests(&bytes, &key, &ids, &recorder);
        let mut names: Vec<_> = found
            .iter()
            .map(|(id, c)| (id.as_str(), c.target.id.as_str()))
            .collect();
        names.sort_unstable();
        assert_eq!(names, [("req-1", "h1"), ("req-3", "h3")]);
        let third = &found.iter().find(|(id, _)| id == "req-3").unwrap().1;
        assert_eq!(third.prefix.len(), 2, "h1 and h2 ran before it");
        let other = JournalKey::random().unwrap();
        assert_eq!(find_requests(&bytes, &other, &ids, &recorder).len(), 0);
    }
}
