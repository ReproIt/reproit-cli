//! Record mode, in the app: `buffer`, `disk`, `journal`, `memory`, `redact`,
//! `sample`, and `sink`. Replay: `serve`, `matcher`, `timers`, `compare`,
//! `minimize`, and for seeded replay `seed`, `turns`, and `bridge`. Root cause: `diff`.

pub mod bridge;
pub mod buffer;
pub mod compare;
mod crash_limit;
pub mod deadline;
pub mod diff;
pub mod disk;
mod in_flight;
pub mod journal;
pub mod matcher;
pub mod memory;
pub mod minimize;
pub mod redact;
pub mod sample;
pub mod seed;
pub mod serve;
pub mod sink;
pub mod timers;
pub mod turns;

#[cfg(test)]
pub(crate) mod test_support {
    use reproit_record::{
        Body, Capture, CaptureId, Effect, Input, Label, Operation, OperationId, Outcome,
        Replayability, Revision,
    };
    use serde_json::Value;

    use crate::redact::Redactor;
    use crate::sink::seal::{Opener, Seal, generate};

    /// What default masking makes of a string that no rule masked: the
    /// string, or its mask (decision 244).
    pub fn defaulted(redactor: &Redactor, text: &str) -> String {
        if crate::redact::stays_raw(text) {
            text.to_owned()
        } else {
            redactor.mask(text)
        }
    }

    /// A key pair made once per test run, so no private key is committed.
    pub fn keys() -> &'static (Seal, Opener) {
        static KEYS: std::sync::OnceLock<(Seal, Opener)> = std::sync::OnceLock::new();
        KEYS.get_or_init(|| {
            let (public, private) = generate();
            let opener = Opener::parse(Some(&private)).unwrap();
            (Seal::parse(&public).unwrap(), opener)
        })
    }

    /// A capture the test seal sealed.
    pub fn opened(sealed: &[u8]) -> Capture {
        reproit_record::decode_capture(&keys().1.open(sealed).unwrap()).unwrap()
    }

    pub fn http_input(method: &str, path: &str, body: Value) -> Input {
        let body = if body.is_null() {
            Body::Empty
        } else {
            Body::Json { value: body }
        };
        Input::Http {
            method: method.into(),
            path: path.into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body,
        }
    }

    pub fn capture_with(input: Input, effects: Vec<Effect>, response: Value) -> Capture {
        let body = if response.is_null() {
            Body::Empty
        } else {
            Body::Json { value: response }
        };
        let outcome = Outcome::new(200, vec![], body, None);
        let operation = |id: &str, input: Input, effects: Vec<Effect>| Operation {
            id: OperationId::try_from(id.to_owned()).unwrap(),
            name: "GET /x".into(),
            parent: None,
            input,
            effects,
            outcome: outcome.clone(),
            span: None,
        };
        Capture {
            format: reproit_record::Format::CURRENT,
            id: CaptureId::try_from("f-1".to_owned()).unwrap(),
            label: Label::Success,
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "test".into(),
            os: None,
            sdk_version: "0".into(),
            request_id: None,
            captured_at_ms: 0,
            replayability: Replayability::Complete,
            startup: operation("startup", Input::Startup {}, vec![]),
            prefix: vec![],
            target: operation("h1", input, effects),
            children: vec![],
            expected: outcome.clone(),
            expect: reproit_record::Expect::Recorded,
            ported: None,
            crash: None,
            mask_key: None,
            subjects: vec![],
            proof: None,
        }
    }

    /// `crash_captures_with` with the recorder's own assembly and no crash limit.
    pub(crate) fn crash_captures(
        recovered: crate::journal::Recovered,
        source: reproit_record::CrashSource,
        peak_bytes: Option<u64>,
        reported: Option<&std::collections::HashSet<OperationId>>,
        recorder: &crate::buffer::Recorder,
    ) -> Vec<Capture> {
        let how = (source, peak_bytes, reported);
        let id = |label| recorder.capture_id(label);
        crate::journal::crash_captures_with(recovered, how, &id, &mut |_| true)
    }
}
