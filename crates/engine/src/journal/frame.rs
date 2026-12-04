//! The clear frame of a sealed journal record (decision 176): the record
//! kind, the operation token, and the subject masks. A next start that has
//! no journal key reads the frames to find the unfinished operations, and
//! uploads their records still sealed (`sealed_crash`).
//!
//! No frame holds personal data. A kind is one of seven fixed values. A token
//! is an operation ID that the SDK made from counters (`startup`, `h12`,
//! `h12/t3`), or a keyed digest of any other ID (`seal::RecordKey::token`).
//! A subject is a mask: the subject index already stores it in clear.
//!
//! Layout: kind (1 byte), token length (1 byte), token, subject count
//! (1 byte), then 16 bytes for each subject.

use std::borrow::Cow;

use serde::Deserialize;

/// The bytes of one subject mask (32 hex digits).
pub(crate) const SUBJECT_BYTES: usize = 16;
/// A record holds at most this many subjects in its frame.
pub(crate) const FRAME_SUBJECTS: usize = u8::MAX as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A record whose kind the writer could not read. It is still sealed.
    Other = 0,
    Begin = 1,
    Input = 2,
    Effect = 3,
    Incomplete = 4,
    End = 5,
    Fatal = 6,
    Pressure = 7,
}

impl Kind {
    fn of_word(word: &[u8]) -> Kind {
        match word {
            b"begin" => Kind::Begin,
            b"input" => Kind::Input,
            b"effect" => Kind::Effect,
            b"incomplete" => Kind::Incomplete,
            b"end" => Kind::End,
            b"fatal" => Kind::Fatal,
            b"pressure" => Kind::Pressure,
            _ => Kind::Other,
        }
    }

    fn of_byte(byte: u8) -> Kind {
        [
            Kind::Begin,
            Kind::Input,
            Kind::Effect,
            Kind::Incomplete,
            Kind::End,
            Kind::Fatal,
            Kind::Pressure,
        ]
        .into_iter()
        .find(|kind| *kind as u8 == byte)
        .unwrap_or(Kind::Other)
    }
}

/// The clear part of one record.
pub(crate) struct Frame<'a> {
    pub kind: Kind,
    /// Empty for a fatal error outside an operation.
    pub token: &'a [u8],
    subjects: &'a [u8],
}

impl Frame<'_> {
    pub(crate) fn subjects(&self) -> impl Iterator<Item = &[u8; SUBJECT_BYTES]> {
        self.subjects.as_chunks::<SUBJECT_BYTES>().0.iter()
    }
}

/// Appends the frame of a record to `out`. A token above 255 bytes cannot
/// come from an `OperationId`, and only the first `FRAME_SUBJECTS` subjects
/// are kept.
pub(crate) fn write(out: &mut Vec<u8>, kind: Kind, token: &str, subjects: &[[u8; SUBJECT_BYTES]]) {
    let token = &token.as_bytes()[..token.len().min(u8::MAX.into())];
    let subjects = &subjects[..subjects.len().min(FRAME_SUBJECTS)];
    out.push(kind as u8);
    out.push(u8::try_from(token.len()).unwrap_or(u8::MAX));
    out.extend_from_slice(token);
    out.push(u8::try_from(subjects.len()).unwrap_or(u8::MAX));
    for subject in subjects {
        out.extend_from_slice(subject);
    }
}

/// The frame at the start of `record`, and its length.
pub(crate) fn split(record: &[u8]) -> Option<(Frame<'_>, usize)> {
    let kind = Kind::of_byte(*record.first()?);
    let token_end = 2 + usize::from(*record.get(1)?);
    let token = record.get(2..token_end)?;
    let count = usize::from(*record.get(token_end)?);
    let end = token_end + 1 + count * SUBJECT_BYTES;
    let subjects = record.get(token_end + 1..end)?;
    let frame = Frame {
        kind,
        token,
        subjects,
    };
    Some((frame, end))
}

/// The kind and operation ID of a record's JSON. The writers put `t` and
/// `id` first. A record that the redaction parsed again can have its keys in
/// another order, so it is parsed.
pub(crate) fn kind_and_id(json: &[u8]) -> (Kind, Option<Cow<'_, str>>) {
    #[derive(Deserialize)]
    struct Head {
        t: String,
        #[serde(default)]
        id: Option<String>,
    }
    if let Some(found) = leading_kind_and_id(json) {
        return found;
    }
    match serde_json::from_slice::<Head>(json) {
        Ok(head) => (Kind::of_word(head.t.as_bytes()), head.id.map(Cow::Owned)),
        Err(_) => (Kind::Other, None),
    }
}

fn leading_kind_and_id(json: &[u8]) -> Option<(Kind, Option<Cow<'_, str>>)> {
    let rest = json.strip_prefix(br#"{"t":""#)?;
    let word_end = memchr::memchr(b'"', rest)?;
    let kind = Kind::of_word(&rest[..word_end]);
    let rest = rest[word_end + 1..].strip_prefix(br#","id":"#)?;
    if rest.starts_with(b"null") {
        return Some((kind, None));
    }
    let rest = rest.strip_prefix(b"\"")?;
    let id = &rest[..memchr::memchr(b'"', rest)?];
    // An operation ID has no escape, so a backslash is a different record.
    if memchr::memchr(b'\\', id).is_some() {
        return None;
    }
    Some((kind, Some(Cow::Borrowed(std::str::from_utf8(id).ok()?))))
}

/// True for an ID that the SDK makes from counters: `startup` or `h<n>`,
/// then `/t<n>` for a task and `/j<n>` for a job, at any depth.
pub(crate) fn generated_id(id: &str) -> bool {
    let numbered = |part: &str, tag: char| {
        part.strip_prefix(tag)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut parts = id.split('/');
    let first = parts.next().unwrap_or_default();
    (first == "startup" || numbered(first, 'h'))
        && parts.all(|part| numbered(part, 't') || numbered(part, 'j'))
}

/// True for the token of a spawned task: no crash capture targets one,
/// because it is replayed inside its parent.
pub(crate) fn is_task(token: &[u8]) -> bool {
    let last = token.rsplit(|b| *b == b'/').next().unwrap_or_default();
    token.contains(&b'/')
        && last.first() == Some(&b't')
        && last.len() > 1
        && last[1..].iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_round_trips_and_a_short_one_does_not_split() {
        let mut out = Vec::new();
        write(&mut out, Kind::Effect, "h3/t1", &[[7; 16], [9; 16]]);
        out.extend_from_slice(b"sealed");
        let (frame, len) = split(&out).unwrap();
        assert_eq!(
            (frame.kind, frame.token),
            (Kind::Effect, b"h3/t1".as_slice())
        );
        assert_eq!(frame.subjects().collect::<Vec<_>>(), [&[7; 16], &[9; 16]]);
        assert_eq!(&out[len..], b"sealed");
        for cut in 0..len {
            assert!(split(&out[..cut]).is_none(), "{cut}");
        }
    }

    #[test]
    fn the_kind_and_id_come_from_the_leading_keys_or_a_parse() {
        let effect = br#"{"t":"effect","id":"h2","call":{},"result":1}"#;
        assert_eq!(kind_and_id(effect), (Kind::Effect, Some("h2".into())));
        let fatal = br#"{"t":"fatal","id":null,"error":{}}"#;
        assert_eq!(kind_and_id(fatal), (Kind::Fatal, None));
        // Redaction parses an end record into a map, which sorts its keys.
        let sorted = br#"{"error":null,"id":"job-7","status":500,"t":"end"}"#;
        assert_eq!(kind_and_id(sorted), (Kind::End, Some("job-7".into())));
        assert_eq!(kind_and_id(b"not json"), (Kind::Other, None));
    }

    #[test]
    fn only_counter_ids_are_generated_and_only_t_children_are_tasks() {
        for id in ["startup", "h1", "h12/t3", "h1/j2/t0", "startup/t4"] {
            assert!(generated_id(id), "{id}");
        }
        for id in [
            "", "h", "hx", "order-12", "h1/x2", "h1/t", "555-0100", "h1/",
        ] {
            assert!(!generated_id(id), "{id}");
        }
        assert!(is_task(b"h1/t2") && is_task(b"startup/j1/t0"));
        assert!(!is_task(b"h1") && !is_task(b"h1/j2") && !is_task(b"t2") && !is_task(b"h1/t"));
    }
}
