//! What happens to a capture, in flow order.
//!
//! Record mode, in the app:
//!
//! 1. `buffer`: open operations collect effects. Finished operations enter a
//!    ring buffer. A failure or a sampled success becomes a capture.
//!    `journal` keeps the same operations in a file that outlives a crash,
//!    and turns the unfinished ones of an ended process into crash captures.
//!    `memory` maps that file and reads memory use.
//! 2. `redact`: secrets become stable masks before anything is written.
//! 3. `sample`: which finished operations are captured.
//! 4. `sink`: the bounded uploader and the capture store.
//!
//! Replay, between the CLI and the app:
//!
//! 5. `serve`: the replay socket, its frames, and both of its ends.
//! 6. `matcher`: the recorded result for each live call.
//! 7. `timers`: virtual timers that fire at once, in recorded order.
//! 8. `compare`: the verdict for a replayed outcome.
//! 9. `minimize`: delta debugging on the prefix and the body.

pub mod buffer;
pub mod journal;
pub mod memory;
pub mod redact;
pub mod sample;
pub mod sink;

pub mod serve;

pub mod matcher;
pub mod timers;

pub mod compare;
pub mod minimize;

#[cfg(test)]
pub(crate) mod test_support {
    use reproit_record::{
        Body, Capture, CaptureId, Effect, Input, Label, Operation, OperationId, Outcome,
        Replayability, Revision,
    };
    use serde_json::Value;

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
        };
        Capture {
            id: CaptureId::try_from("c-1".to_owned()).unwrap(),
            label: Label::Success,
            revision: Revision::try_from("abcdef0".to_owned()).unwrap(),
            runtime: "test".into(),
            sdk_version: "0".into(),
            request_id: None,
            captured_at_ms: 0,
            replayability: Replayability::Complete,
            startup: operation("startup", Input::Startup {}, vec![]),
            prefix: vec![],
            target: operation("h1", input, effects),
            children: vec![],
            expected: outcome.clone(),
            ported: None,
            crash: None,
        }
    }
}
