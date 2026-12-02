//! Fresh random values for a kept check. A capture stores random results
//! raw, because replay needs them, so a committed check could let a reader
//! make the app's tokens again. Keep gives each one new bytes of the same
//! length, also where its hex or UUID form appears, so a random ID still
//! matches. It stores them only when replay still gives the same verdict.

use reproit_engine::minimize::ddmin;
use reproit_engine::redact::scrub_value;
use reproit_record::{Capture, EffectKind, Verdict};
use serde_json::{Value, json};

use crate::error::CliError;

/// A shorter value is not replaced in other text, where it can match by chance.
const MIN_REPLACED_BYTES: usize = 8;

/// One random result: the operation (in `Capture::operations` order), the
/// effect index, and the recorded and new bytes.
#[derive(Clone, Debug)]
pub struct Draw {
    at: (usize, usize),
    old: Vec<u8>,
    new: Vec<u8>,
}

/// Each random result of `capture`, with new bytes from `fill`.
pub fn draws(
    capture: &Capture,
    mut fill: impl FnMut(&mut [u8]) -> Result<(), CliError>,
) -> Result<Vec<Draw>, CliError> {
    let mut draws = Vec::new();
    for (operation, op) in capture.operations().enumerate() {
        for (effect, recorded) in op.effects.iter().enumerate() {
            let ok = recorded.result.get("ok").and_then(Value::as_str);
            if let (EffectKind::Random, Some(Ok(old))) = (recorded.kind(), ok.map(hex::decode)) {
                let mut new = vec![0; old.len()];
                fill(&mut new)?;
                let at = (operation, effect);
                draws.push(Draw { at, old, new });
            }
        }
    }
    Ok(draws)
}

/// `capture` with the new bytes of `chosen`, also in place of their old hex
/// and UUID forms everywhere else.
pub fn refreshed(capture: &Capture, chosen: &[Draw]) -> Result<Capture, CliError> {
    let mut pairs = Vec::new();
    for draw in chosen.iter().filter(|d| d.old.len() >= MIN_REPLACED_BYTES) {
        pairs.push((hex::encode(&draw.old), hex::encode(&draw.new)));
        if draw.old.len() == 16 {
            pairs.push((uuid(&draw.old), uuid(&draw.new)));
        }
    }
    let mut value = serde_json::to_value(capture).unwrap_or(Value::Null);
    scrub_value(&mut value, &pairs);
    let mut fresh: Capture = serde_json::from_value(value)
        .map_err(|e| CliError::capture(&capture.id, format!("new random values: {e}")))?;
    for (index, operation) in fresh.operations_mut().enumerate() {
        for (at, effect) in operation.effects.iter_mut().enumerate() {
            if let Some(draw) = chosen.iter().find(|d| d.at == (index, at)) {
                effect.result = json!({ "ok": hex::encode(&draw.new) });
            }
            effect.call_key = effect.call.key();
        }
        operation.outcome.body_digest = operation.outcome.body.digest();
    }
    fresh.expected.body_digest = fresh.expected.body.digest();
    Ok(fresh)
}

/// `capture` with new random values when `verdict_of` it still gives
/// `holds`. Else an error that names the values whose refresh changes the
/// verdict, found by delta debugging within `budget` replays.
pub fn fresh(
    capture: &Capture,
    draws: &[Draw],
    holds: Verdict,
    budget: &mut usize,
    verdict_of: &mut dyn FnMut(&Capture) -> Result<Verdict, CliError>,
) -> Result<Capture, CliError> {
    if draws.is_empty() {
        return Ok(capture.clone());
    }
    let all = refreshed(capture, draws)?;
    let mut changed = verdict_of(&all)?;
    if changed == holds {
        return Ok(all);
    }
    let mut failure = None;
    let matter = ddmin(
        draws,
        budget,
        &mut |subset| match refreshed(capture, subset).and_then(|c| verdict_of(&c)) {
            Ok(verdict) if verdict != holds => {
                changed = verdict;
                true
            }
            Ok(_) => false,
            Err(error) => {
                failure.get_or_insert(error);
                false
            }
        },
    );
    if let Some(error) = failure {
        return Err(error);
    }
    let operations: Vec<_> = capture.operations().collect();
    let lines = matter.iter().map(|Draw { at: (op, at), .. }| {
        let (name, effect) = (&operations[*op].name, &operations[*op].effects[*at]);
        let (seq, call) = (effect.seq, effect.call.summary());
        format!("\n  {name} effect {seq}: {call}: {holds} -> {changed}")
    });
    let reason = format!(
        "not kept: its verdict needs these recorded random values, and a kept check must not \
         hold them:{}",
        lines.collect::<String>()
    );
    Err(CliError::capture(&capture.id, reason))
}

/// The version 4 UUID that both SDKs make from 16 random bytes.
fn uuid(bytes: &[u8]) -> String {
    let mut bytes = bytes.to_vec();
    (bytes[6], bytes[8]) = (bytes[6] & 0x0f | 0x40, bytes[8] & 0x3f | 0x80);
    let mut text = hex::encode(bytes);
    for at in [20, 16, 12, 8] {
        text.insert(at, '-');
    }
    text
}

#[cfg(test)]
mod tests {
    use reproit_record::{Call, Effect, decode_capture};

    use super::*;

    /// A real kept login check: a random session UUID that only feeds the
    /// key of a cache `SET`.
    fn login() -> Capture {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/todo-axum/reproit/kept/s-1796210625449-5dec8312e.json");
        decode_capture(&std::fs::read(path).unwrap()).unwrap()
    }

    fn filled_with(byte: u8) -> impl FnMut(&mut [u8]) -> Result<(), CliError> {
        move |dest| {
            dest.fill(byte);
            Ok(())
        }
    }

    /// The session key of the cache `SET` that follows the random UUID.
    fn session_key(capture: &Capture) -> String {
        let set = capture.target.effects.iter().find_map(|e| match &e.call {
            Call::Cache { command, args } if command == "SET" => Some(args[0].clone()),
            _ => None,
        });
        set.unwrap().as_str().unwrap().to_owned()
    }

    const OLD: &str = "73d8a7c3531de049ef96cbf7e13c2770";
    const OLD_UUID: &str = "73d8a7c3-531d-4049-af96-cbf7e13c2770";

    #[test]
    fn a_refresh_keeps_the_length_and_the_uuid_form() {
        let capture = login();
        assert_eq!(uuid(&hex::decode(OLD).unwrap()), OLD_UUID);
        let draws = draws(&capture, filled_with(0xab)).unwrap();
        let fresh = refreshed(&capture, &draws).unwrap();
        let text = serde_json::to_string(&fresh).unwrap();
        assert!(
            !text.contains(OLD) && !text.contains(OLD_UUID),
            "an old value is left"
        );
        let random = &fresh.target.effects[2];
        assert_eq!(random.result, json!({ "ok": "ab".repeat(16) }));
        assert_eq!(random.call, capture.target.effects[2].call);
        let key = session_key(&fresh);
        assert_eq!(key, "session:abababab-abab-4bab-abab-abababababab");
        // The cache call key follows its new argument, the others stay.
        for (new, old) in fresh.target.effects.iter().zip(&capture.target.effects) {
            assert_eq!(new.call_key, new.call.key());
            assert_eq!(new.call_key == old.call_key, new.call == old.call);
        }
        // Short draws get new bytes of the same length too.
        for draw in &draws {
            assert_eq!(
                (draw.new.len(), draw.new != draw.old),
                (draw.old.len(), true)
            );
        }
    }

    /// Replay as the app would see it: the session key must be the UUID of
    /// the random bytes, or the cache call has no recording.
    fn replay_login(capture: &Capture) -> Verdict {
        let bytes = capture.target.effects[2].result["ok"].as_str().unwrap();
        let matches =
            session_key(capture) == format!("session:{}", uuid(&hex::decode(bytes).unwrap()));
        if matches {
            Verdict::Same
        } else {
            Verdict::Diverged
        }
    }

    #[test]
    fn a_random_value_that_only_feeds_an_id_is_refreshed() {
        let capture = login();
        let draws = draws(&capture, filled_with(0x5c)).unwrap();
        assert_eq!(draws.len(), 1);
        let mut budget = 256;
        let mut replays = 0;
        let fresh = fresh(&capture, &draws, Verdict::Same, &mut budget, &mut |c| {
            replays += 1;
            Ok(replay_login(c))
        })
        .unwrap();
        assert_eq!((replays, budget), (1, 256));
        let text = serde_json::to_string(&fresh).unwrap();
        for draw in &draws {
            assert!(!text.contains(&hex::encode(&draw.old)));
        }
    }

    #[test]
    fn a_random_value_whose_exact_value_matters_is_named() {
        // `Math.random() < 0.5` was true, so the request failed.
        let mut capture = login();
        let call = Call::Random {
            bytes: 8,
            api: Some("Math.random".into()),
        };
        let coin = Effect::new(6, call, json!({ "ok": "0000000000000010" }));
        capture.target.effects.push(coin);
        let heads = |c: &Capture| {
            let bytes = hex::decode(c.target.effects[6].result["ok"].as_str().unwrap()).unwrap();
            // `Math.random` divides the top 53 bits by 2^53.
            u64::from_le_bytes(bytes.try_into().unwrap()) >> 11 < 1 << 52
        };
        assert!(heads(&capture));
        let draws = draws(&capture, filled_with(0xff)).unwrap();
        let mut budget = 256;
        let refused = fresh(
            &capture,
            &draws,
            Verdict::StillFails,
            &mut budget,
            &mut |c| {
                let session = replay_login(c);
                let fails = heads(c) && session == Verdict::Same;
                Ok(match (fails, session) {
                    (true, _) => Verdict::StillFails,
                    (false, Verdict::Same) => Verdict::Fixed,
                    (false, other) => other,
                })
            },
        );
        let message = refused.unwrap_err().to_string();
        assert!(
            message.contains("needs these recorded random values"),
            "{message}"
        );
        let line = "POST /login effect 6: random 8 bytes from Math.random: still_fails -> fixed";
        assert!(message.contains(line), "{message}");
        assert_eq!(message.matches(" effect ").count(), 1, "{message}");
        assert!(budget < 256);
    }

    #[test]
    fn a_check_with_no_random_value_is_unchanged() {
        let mut capture = login();
        for operation in capture.operations_mut() {
            operation.effects.retain(|e| e.kind() != EffectKind::Random);
        }
        let draws = draws(&capture, filled_with(1)).unwrap();
        let mut budget = 256;
        let kept = fresh(
            &capture,
            &draws,
            Verdict::Same,
            &mut budget,
            &mut |_| unreachable!(),
        );
        assert_eq!(kept.unwrap(), capture);
    }
}
