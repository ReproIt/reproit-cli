//! Fresh random values for a kept check: with the raw results, a reader could make the
//! app's tokens again. Keep gives each new bytes of the same length, also in its hex and
//! UUID forms, and stores them only when replay gives the same verdict.

use reproit_engine::minimize::ddmin;
use reproit_engine::redact::{Redactor, random_forms, replace_texts, uuid_form};
use reproit_record::config::Redact;
use reproit_record::{Capture, EffectKind, Verdict};
use serde_json::{Value, json};

use crate::error::CliError;

/// A shorter value is not replaced in other text, where it can match by chance.
const MIN_REPLACED_BYTES: usize = 8;

/// One random result: (operation in `Capture::operations` order, effect
/// index), and the recorded and new bytes.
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
            let ok = recorded.result().get("ok").and_then(Value::as_str);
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
            pairs.push((uuid_form(&draw.old), uuid_form(&draw.new)));
        }
    }
    let mut fresh = replaced(capture, &pairs)?;
    for (index, operation) in fresh.operations_mut().enumerate() {
        for (at, effect) in operation.effects.iter_mut().enumerate() {
            if let Some(draw) = chosen.iter().find(|d| d.at == (index, at)) {
                effect.end = reproit_record::End::Result {
                    result: json!({ "ok": hex::encode(&draw.new) }),
                };
            }
        }
    }
    Ok(fresh)
}

/// `capture` with each `(old, new)` text of `pairs` replaced everywhere.
fn replaced(capture: &Capture, pairs: &[(String, String)]) -> Result<Capture, CliError> {
    let mut value = serde_json::to_value(capture).unwrap_or(Value::Null);
    replace_texts(&mut value, pairs);
    let mut out: Capture = serde_json::from_value(value)
        .map_err(|e| CliError::capture(&capture.id, format!("new random values: {e}")))?;
    rekey(&mut out);
    Ok(out)
}

/// Makes every call key and body digest of an edited capture again.
pub fn rekey(capture: &mut Capture) {
    for operation in capture.operations_mut() {
        for effect in &mut operation.effects {
            effect.call_key = effect.call.key();
        }
        operation.outcome.body_digest = operation.outcome.body.digest();
    }
    capture.expected.body_digest = capture.expected.body.digest();
}

/// `kept` with a mask for each random value of `drawn_from` whose call the shrink removed:
/// it only has to match itself, and a kept check holds no session ID.
pub fn mask_orphans(kept: &Capture, drawn_from: &Capture) -> Result<Capture, CliError> {
    let left = random_forms(kept);
    let orphan = |f: &String| !left.contains(f) && f.len() >= 2 * MIN_REPLACED_BYTES;
    let orphans = random_forms(drawn_from).into_iter().filter(orphan);
    let masker = Redactor::new(Redact::default());
    let pairs: Vec<(String, String)> = orphans.map(|f| (f.clone(), masker.mask(&f))).collect();
    if pairs.is_empty() {
        return Ok(kept.clone());
    }
    replaced(kept, &pairs)
}

/// `capture` with new random values when `verdict_of` it still gives `holds`. Else an error
/// with the values whose refresh changes the verdict, by delta debugging in `budget` replays.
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
    let mut matters = |s: &[Draw]| match refreshed(capture, s).and_then(|c| verdict_of(&c)) {
        Ok(verdict) if verdict != holds => {
            changed = verdict;
            true
        }
        Ok(_) => false,
        Err(error) => {
            failure.get_or_insert(error);
            false
        }
    };
    let matter = ddmin(draws, budget, &mut matters);
    failure.map_or(Ok(()), Err)?;
    if matter.is_empty() {
        // The recorded values changed it too: replay did not repeat its verdict (decision 387).
        let reason = format!(
            "not kept: replay gave {changed}, not {holds}, also with the recorded random values, \
             so its verdict does not repeat. Run keep again"
        );
        return Err(CliError::capture(&capture.id, reason));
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

#[cfg(test)]
mod tests {
    use reproit_record::{Call, Effect, decode_capture};

    use super::*;

    /// A real kept login check: a random session UUID that only feeds the
    /// key of a cache `SET`. It is found by its route, because acceptance
    /// writes the kept checks again with new IDs.
    fn login() -> Capture {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/todo-axum/reproit/kept");
        let captures = std::fs::read_dir(dir).unwrap().map(|entry| {
            let path = entry.unwrap().path();
            decode_capture(&std::fs::read(path).unwrap()).unwrap()
        });
        let mut logins = captures.filter(|c| c.target.name == "POST /login");
        logins.next().expect("a kept login check")
    }

    /// The random bytes of the login, in hex and in their UUID form.
    fn old(capture: &Capture) -> (String, String) {
        let hex = capture.target.effects[2].result()["ok"].as_str().unwrap();
        (hex.to_owned(), uuid_form(&hex::decode(hex).unwrap()))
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

    /// Regression (step 13 acceptance): the shrink dropped the login that drew
    /// the session UUID, a later operation still held it, and keep refused
    /// the raw value under `sid`.
    #[test]
    fn a_random_value_whose_call_is_gone_becomes_a_mask() {
        let login = login();
        let (old, old_uuid) = old(&login);
        let mut shrunk = login.clone();
        let random = |e: &reproit_record::Effect| matches!(e.call, Call::Random { .. });
        shrunk.target.effects.retain(|e| !random(e));
        let masked = mask_orphans(&shrunk, &login).unwrap();
        let text = serde_json::to_string(&masked).unwrap();
        assert!(!text.contains(&old) && !text.contains(&old_uuid), "{text}");
        assert!(session_key(&masked).starts_with("session:redacted-"));
        // A random value whose call is still there stays as it is.
        let kept = mask_orphans(&login, &login).unwrap();
        assert_eq!(session_key(&kept), session_key(&login));
    }

    #[test]
    fn a_refresh_keeps_the_length_and_the_uuid_form() {
        let capture = login();
        let (old, old_uuid) = old(&capture);
        assert!(session_key(&capture).ends_with(&old_uuid));
        let draws = draws(&capture, filled_with(0xab)).unwrap();
        let fresh = refreshed(&capture, &draws).unwrap();
        let text = serde_json::to_string(&fresh).unwrap();
        assert!(
            !text.contains(&old) && !text.contains(&old_uuid),
            "an old value is left"
        );
        let random = &fresh.target.effects[2];
        assert_eq!(*random.result(), json!({ "ok": "ab".repeat(16) }));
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
        let bytes = capture.target.effects[2].result()["ok"].as_str().unwrap();
        let matches =
            session_key(capture) == format!("session:{}", uuid_form(&hex::decode(bytes).unwrap()));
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
            let bytes = hex::decode(c.target.effects[6].result()["ok"].as_str().unwrap()).unwrap();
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

    /// Regression (Windows under load): replay gave another verdict also with
    /// the recorded values, and keep blamed random values with an empty list.
    #[test]
    fn a_verdict_that_does_not_repeat_blames_no_random_value() {
        let capture = login();
        let draws = draws(&capture, filled_with(0xff)).unwrap();
        let mut budget = 256;
        let refused = fresh(&capture, &draws, Verdict::Fixed, &mut budget, &mut |_| {
            Ok(Verdict::StillFails)
        });
        let message = refused.unwrap_err().to_string();
        assert!(!message.contains("random values, and"), "{message}");
        let reason = "replay gave still_fails, not fixed, also with the recorded random values";
        assert!(message.contains(reason), "{message}");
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
