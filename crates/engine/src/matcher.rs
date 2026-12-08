//! Finds the recorded result for a live call: the earliest unused effect of the
//! same operation, kind, and call key. A call with no match is a divergence:
//! replay never uses a live system.

use std::collections::{HashMap, HashSet};

use reproit_record::{Body, Call, Capture, Effect, EffectKind, Operation, OperationId};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::compare::{json_differences, shown};
use crate::redact::json_text::masked_text_matches;
use crate::redact::mask_match::{masked_free_text_matches, with_recorded_masks};
use crate::redact::{Redactor, is_masked};
use crate::serve::{Divergence, SeededCall, is_ordered_state_call};

pub struct Matcher {
    operations: HashMap<OperationId, Vec<Slot>>,
    /// The name of each operation other than the target, for divergences.
    names: HashMap<OperationId, String>,
    /// Seeded replay: drivers read the clock a different number of times, so
    /// an extra clock read repeats the latest recorded value in the operation.
    pub seeded: bool,
    crash: Option<CrashTarget>,
    /// New startup reads that took a stand-in, seeded by the capture ID (decision 260).
    pub startup_new: u32,
    seed: String,
    /// The redactor that made the capture's masks, when replay holds its key.
    masker: Option<&'static Redactor>,
    /// Operations at the effect limit, and the first call past each cut (306).
    cut: HashSet<OperationId>,
    past_cut: Vec<(OperationId, String)>,
    /// A crashed or cancelled target: at its cut it reached the crash.
    failed: Option<OperationId>,
}

struct Slot {
    effect: Effect,
    used: bool,
}

/// The target of a crash capture. A fix runs past the crash, where nothing
/// was recorded, so a new clock read there repeats the latest recorded
/// value of the clock (decision 255).
struct CrashTarget {
    id: OperationId,
    clocks: Vec<(Call, Value)>,
    point: CrashPoint,
}

/// Where the recording of a crash target ends (decision 279).
enum CrashPoint {
    /// At a call with no end. New timers spend the time left (decision 240).
    Waits { left_ms: u64 },
    /// After the last effect, at the first call replay cannot serve (266).
    After { reached: Option<String> },
}

impl Matcher {
    pub fn new(capture: &Capture) -> Matcher {
        let slots = |operation: &Operation| {
            // Answered rows are seed state for seeded replay, not a result:
            // strict replay of that read diverges and goes to seeded replay.
            // An answer of a read with a computed column is its result (314).
            let state = |e: &Effect| e.call.statement().is_some() && !crate::seed::serves(e);
            let effects = (operation.effects.iter()).filter(|e| !(e.is_answer() && state(e)));
            let slot = |effect: &Effect| Slot {
                effect: effect.clone(),
                used: false,
            };
            (operation.id.clone(), effects.map(slot).collect())
        };
        let operations = capture.operations().map(slots).collect();
        let others = capture.operations().filter(|op| op.id != capture.target.id);
        let names = others.map(|op| (op.id.clone(), op.name.clone())).collect();
        let mut clocks: Vec<(Call, Value)> = Vec::new();
        let effects = capture.operations().flat_map(|op| &op.effects);
        for effect in effects.filter(|e| e.kind() == EffectKind::Clock) {
            clocks.retain(|(call, _)| *call != effect.call);
            clocks.push((effect.call.clone(), effect.result().clone()));
        }
        let point = match capture.pending_wait_ms() {
            Some(left_ms) => CrashPoint::Waits { left_ms },
            None => CrashPoint::After { reached: None },
        };
        let id = capture.target.id.clone();
        let cut: HashSet<OperationId> = capture.replayability.cut().iter().cloned().collect();
        let failed = capture.crash.is_some() || capture.cancelled();
        let failed = failed.then(|| id.clone());
        Matcher {
            operations,
            names,
            seeded: false,
            crash: (capture.crash.is_some() || matches!(point, CrashPoint::Waits { .. }))
                .then_some(CrashTarget { id, clocks, point }),
            startup_new: 0,
            seed: capture.id.to_string(),
            masker: crate::compare::masker(capture),
            cut,
            past_cut: Vec::new(),
            failed,
        }
    }

    /// The recorded position and result for `call`, or the divergence reason.
    /// Seeded replay runs operations at the same time, so the reason names an
    /// operation that is not the target: `h0 (POST /signup): clock wall`.
    pub fn answer(&mut self, operation: &OperationId, call: &Call) -> Result<(u32, Value), String> {
        (self.find(operation, call)).map_err(|reason| match self.names.get(operation) {
            Some(name) if name == operation.as_str() => format!("{operation}: {reason}"),
            Some(name) => format!("{operation} ({name}): {reason}"),
            None => reason,
        })
    }

    fn find(&mut self, operation: &OperationId, call: &Call) -> Result<(u32, Value), String> {
        let masker = self.masker;
        let beyond = self.past_cut.iter().any(|(id, _)| id == operation);
        let slots = self.operations.get_mut(operation).ok_or_else(|| {
            let summary = call.summary();
            format!("{summary} in operation {operation}, which the capture does not contain")
        })?;
        let (kind, key) = (call.kind(), call.key());
        let crash = self.crash.as_mut().filter(|c| c.id == *operation);
        let crash_target = crash.is_some();
        let startup = operation.as_str() == OperationId::STARTUP;
        // A timer's key is its kind only, so it also needs the same delay: a
        // driver's idle timer (pg's pool) must not take the app's timer. A new
        // route reads amid the startup, so a read there takes its own source's.
        let own = startup && matches!(kind, EffectKind::Random | EffectKind::Clock);
        let exact = kind == EffectKind::Timer || own;
        let same = |s: &Slot| !exact || s.effect.call == *call;
        let point = crash.as_deref().map(|c| &c.point);
        let ends = matches!(point, Some(CrashPoint::After { .. }));
        let cut = self.cut.contains(operation);
        let answer = |s: &Slot| s.effect.is_answer();
        // A call with no end can start past the cut, and replay can make fewer
        // calls of one kind, so a recorded call made once more is past it too.
        let waits = |s: &Slot| cut && s.effect.waited_ms().is_some();
        let past = (ends || cut) && slots.iter().all(|s| s.used || answer(s) || waits(s));
        let more = |s: &Slot| s.effect.kind() == kind && s.effect.call_key == key && same(s);
        let repeated = cut && slots.iter().any(more);
        let free = |s: &&mut Slot| {
            let keyed = s.effect.call_key == key || masked_match(&s.effect, call, masker);
            !s.used && s.effect.kind() == kind && keyed && same(s) && !(past && answer(s))
        };
        match slots.iter_mut().find(free) {
            // Recorded order decides a random draw, so the next recording
            // must have its length. Another length means that the code drew
            // in another order (trial 23), so replay stops (decision 251).
            Some(slot) if !same_length(&slot.effect.call, call) => {
                let (live, recorded) = (call.summary(), slot.effect.call.summary());
                Err(format!("{live}, but the next recording is {recorded}"))
            }
            Some(slot) => {
                slot.used = true;
                // A call with no end never answers (decision 240).
                let missing = slot.effect.waited_ms().map(|_| json!({"pending": true}));
                let result = missing.unwrap_or_else(|| slot.effect.result().clone());
                Ok((slot.effect.seq, result))
            }
            // Past a cut nothing is known, also of a timer or the clock (306).
            None if cut && (past || repeated || beyond) => {
                let summary = call.summary();
                if !beyond {
                    self.past_cut.push((operation.clone(), summary.clone()));
                }
                Err(format!("{summary} is past the cut of {operation}"))
            }
            // A timer is recorded when it fires. A timer with no recording was
            // cleared before it fired, so in replay it never fires. In the
            // target of a crash, a new timer that ends before the crash fires.
            None if kind == EffectKind::Timer => {
                // Each one spends its delay of the time to the crash, so a
                // retry loop in a fix ends.
                let point = crash.map(|c| &mut c.point);
                let result = match (call, point) {
                    (Call::Timer { delay_ms }, Some(CrashPoint::Waits { left_ms }))
                        if delay_ms < left_ms =>
                    {
                        *left_ms -= (*delay_ms).max(1);
                        json!({ "ok": { "fired": true, "elapsed": true } })
                    }
                    _ => json!({ "ok": { "fired": false } }),
                };
                Ok((u32::MAX, result))
            }
            // A new startup draw (a route, a log field) gets seeded bytes.
            None if startup && kind == EffectKind::Random => {
                let hex = seeded_bytes(&self.seed, self.startup_new, call);
                self.startup_new += 1;
                hex.map(|hex| (u32::MAX, json!({ "ok": hex })))
                    .ok_or_else(|| call.summary())
            }
            None if kind == EffectKind::Clock && (self.seeded || crash_target || startup) => {
                let same = slots.iter().filter(|s| s.effect.call == *call);
                let latest = same.clone().rfind(|s| s.used).or(same.clone().next());
                let mut clocks = crash.as_deref().into_iter().flat_map(|c| &c.clocks);
                let in_capture = || clocks.find_map(|(c, value)| (c == call).then_some(value));
                let latest = latest.map(|s| s.effect.result()).or_else(in_capture);
                let latest = latest.ok_or_else(|| call.summary())?.clone();
                self.startup_new += u32::from(startup);
                Ok((u32::MAX, latest))
            }
            // The environment belongs to the process: a read that its
            // operation did not record takes the value that the capture
            // recorded for the name elsewhere, when all agree (decision 251).
            // The name of another variable is no help.
            None if kind == EffectKind::Env => {
                let all = self.operations.values().flatten();
                let mut reads = all.filter(|s| s.effect.kind() == kind && s.effect.call_key == key);
                let first = reads.next().map(|s| s.effect.result());
                let agree = first.filter(|f| reads.all(|s| s.effect.result() == *f));
                let value = agree.map(|v| (u32::MAX, v.clone()));
                value.ok_or_else(|| call.summary())
            }
            // Past the last recorded effect of a crash target with no call
            // without an end, a call that replay cannot serve, also with an answer, is
            // the crash (decision 266). Seeded replay runs a seeded call.
            None => {
                let seeds = !self.seeded && call.runs_seeded();
                if let Some(CrashPoint::After { reached }) = crash.map(|c| &mut c.point)
                    && (reached.is_some() || (past && !seeds))
                {
                    reached.get_or_insert_with(|| call.summary());
                }
                Err(call.summary() + &nearest_difference(call, slots))
            }
        }
    }

    /// The crash target and the call where its recording ended (decision 266).
    pub fn ended(&self) -> Option<(&OperationId, &str)> {
        let crash = self.crash.as_ref()?;
        let failed = |(id, _): &&(OperationId, String)| Some(id) == self.failed.as_ref();
        let cut = self.past_cut.iter().find(failed);
        match &crash.point {
            CrashPoint::After { reached: Some(at) } => Some((&crash.id, at.as_str())),
            _ => cut.map(|(id, at)| (id, at.as_str())),
        }
    }

    /// The first call past the cut of an operation that is not the crash (306).
    pub fn past_cut(&self) -> Option<(&OperationId, &str)> {
        let other = |(id, _): &&(OperationId, String)| Some(id) != self.failed.as_ref();
        let past = self.past_cut.iter().find(other);
        past.map(|(id, at)| (id, at.as_str()))
    }

    /// Seeded replay ran a call live: in the crash target it uses its
    /// recording, so a later call can be past the end (decision 266).
    pub fn ran_live(&mut self, operation: &OperationId, call: &Call) {
        let target = self.crash.as_ref().is_some_and(|c| c.id == *operation);
        let tracked = target || self.cut.contains(operation);
        let slots = self.operations.get_mut(operation).filter(|_| tracked);
        let (key, masker) = (call.key(), self.masker);
        let same =
            |s: &&mut Slot| s.effect.call_key == key || masked_match(&s.effect, call, masker);
        let free = |s: &&mut Slot| !s.used && s.effect.kind() == call.kind() && same(s);
        if let Some(slot) = slots.and_then(|slots| slots.iter_mut().find(free)) {
            slot.used = true;
        }
    }
}

/// The `draw`-th new startup draw: the same bytes in each replay of one
/// capture, new bytes for each draw, and at most the 64 KiB of `getRandomValues`.
fn seeded_bytes(seed: &str, draw: u32, call: &Call) -> Option<String> {
    let &Call::Random { bytes, .. } = call else {
        return None;
    };
    let block = |n: u32| Sha256::digest(format!("{seed}/{draw}/{n}"));
    let blocks = (bytes <= 65_536).then(|| (0..bytes.div_ceil(32)).flat_map(block))?;
    Some(hex::encode(blocks.take(bytes as usize).collect::<Vec<_>>()))
}

fn same_length(recorded: &Call, live: &Call) -> bool {
    match (recorded, live) {
        (Call::Random { bytes: was, .. }, Call::Random { bytes: now, .. }) => was == now,
        _ => true,
    }
}

/// Seeded replay: the first live state call of a driven operation that the
/// recording does not hold. A later stop can come from it (trial 11: a changed
/// cache write in the prefix made a later read `incomplete`). An answered read
/// is not in the recording by design, so it does not count.
pub fn first_left(capture: &Capture, calls: &[SeededCall]) -> Option<Divergence> {
    let mut matcher = Matcher::new(capture);
    let effects = capture.operations().flat_map(|op| &op.effects);
    let answered = (effects.filter(|e| e.is_answer())).map(|e| e.call_key.as_str());
    let answered: HashSet<&str> = answered.collect();
    let mut driven = calls.iter().filter(|c| {
        c.operation_id != capture.startup.id
            && is_ordered_state_call(&c.call)
            && !answered.contains(c.call.key().as_str())
    });
    driven.find_map(|seeded| {
        let (operation, call) = (&seeded.operation_id, &seeded.call);
        let reason = matcher.answer(operation, call).err()?;
        Some(Divergence::at(reason, operation, call, None))
    })
}

/// A recorded mask in a database parameter, a cache argument, or an outbound
/// JSON body matches any live value that redaction masks. The app can make the
/// value itself from recorded randomness, the recorded clock, or a constant,
/// so replay holds the real value where the recording holds its mask. Every
/// other value must be equal, so the call key is the recorded one.
fn masked_match(recorded: &Effect, live: &Call, redactor: Option<&Redactor>) -> bool {
    let list = |masks: &[Value], values: &[Value]| {
        (masks.len() == values.len()).then_some(())?;
        let pairs = masks.iter().zip(values);
        let adopted: Vec<Option<Value>> = pairs.map(|(m, v)| with_recorded_masks(m, v)).collect();
        adopted.iter().any(Option::is_some).then(|| {
            let each = adopted.into_iter().zip(values);
            each.map(|(a, v)| a.unwrap_or_else(|| v.clone())).collect()
        })
    };
    let mut rebuilt = live.clone();
    let adopted = match (&recorded.call, &mut rebuilt) {
        (
            Call::Http {
                headers: masks,
                body: stored,
                ..
            },
            Call::Http { headers, body, .. },
        ) => {
            // A header or a text body that default masking masked whole (a
            // body digest, decision 244) takes its recorded mask.
            let mut taken = false;
            for (name, value) in headers.iter_mut() {
                let masked = |(n, m): &&(String, String)| n == name && is_masked(m) && m != value;
                if let Some((_, mask)) = masks.iter().find(masked) {
                    value.clone_from(mask);
                    taken = true;
                }
            }
            let body = match (stored, body) {
                (Body::Json { value: masks }, Body::Json { value }) => {
                    with_recorded_masks(masks, value).map(|adopted| *value = adopted)
                }
                (Body::Text { text: masks }, Body::Text { text }) => {
                    let any = |_: &Value, _: &Value| true;
                    let whole = is_masked(masks) || masked_text_matches(masks, text, &any);
                    whole.then(|| text.clone_from(masks))
                }
                _ => None,
            };
            (taken || body.is_some()).then_some(())
        }
        (stored, rebuilt) => {
            let masks = stored.statement().map(|(_, _, masks)| masks);
            let values = live.statement().map(|(_, _, values)| values);
            let params = masks.zip(values).and_then(|(m, v)| list(m, v));
            let sql = adopt_sql(stored, rebuilt, redactor);
            let params = params.zip(rebuilt.params_mut()).map(|(p, old)| *old = p);
            params.or(sql)
        }
    };
    adopted.is_some() && rebuilt.key() == recorded.call_key
}

/// SQL text with a mask where the app sends a constant that redaction masks,
/// such as a seed email (decision 241), takes the recorded text.
fn adopt_sql(recorded: &Call, live: &mut Call, masker: Option<&Redactor>) -> Option<()> {
    let (Call::Database { sql: masks, .. }, Call::Database { sql, .. }) = (recorded, live) else {
        return None;
    };
    let rules = crate::buffer::rules_redactor();
    masked_free_text_matches(masks, sql, rules, masker).then(|| sql.clone_from(masks))
}

/// The first field in which the closest unused recording of the same kind
/// differs from `call`, so a divergence names the exact change.
fn nearest_difference(call: &Call, slots: &[Slot]) -> String {
    let live = serde_json::to_value(call).unwrap_or(Value::Null);
    let mut best: Option<(usize, String)> = None;
    let unused = |s: &&Slot| !s.used && s.effect.kind() == call.kind();
    for slot in slots.iter().filter(unused) {
        let recorded = serde_json::to_value(&slot.effect.call).unwrap_or(Value::Null);
        let mut differences = Vec::new();
        json_differences("", Some(&recorded), Some(&live), &mut differences);
        // A missing field and null are the same call.
        differences.retain(|(_, l, r)| l.unwrap_or(&Value::Null) != r.unwrap_or(&Value::Null));
        let fewer = best.as_ref().is_none_or(|(n, _)| differences.len() < *n);
        if fewer && let Some((path, l, r)) = differences.first() {
            let (l, r) = (shown(*l, 120), shown(*r, 120));
            best = Some((differences.len(), format!("{path}: recorded {l}, now {r}")));
        }
    }
    let found = best.map(|(_, first)| format!(" (nearest recording differs at {first})"));
    found.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{capture_with, http_input};
    use reproit_record::{End, System};

    fn query(id: i64) -> Call {
        Call::Database {
            system: System::Postgres,
            sql: "SELECT * FROM todos WHERE id = $1".into(),
            params: vec![json!(id)],
        }
    }

    /// Answered rows are seed state, not a result: strict replay of the read
    /// diverges, so the check goes to seeded replay (decision 178).
    #[test]
    fn answered_rows_are_not_served_and_an_answered_response_is() {
        let mut rows = Effect::new(0, query(3), Value::Null);
        rows.end = End::Answer {
            result: json!({"ok": {"rows": [{"id": 3}]}}),
        };
        let env = Call::Env { name: "PAY".into() };
        let mut value = Effect::new(1, env.clone(), Value::Null);
        value.end = End::Answer {
            result: json!({"ok": {"value": "x"}}),
        };
        let capture = capture_with(
            http_input("GET", "/", Value::Null),
            vec![rows, value],
            Value::Null,
        );
        let mut matcher = Matcher::new(&capture);
        let target = capture.target.id.clone();
        assert!(matcher.answer(&target, &query(3)).is_err());
        assert_eq!(matcher.answer(&target, &env).unwrap().0, 1);
    }

    #[test]
    fn matches_by_key_then_recorded_order() {
        let effects = vec![
            Effect::new(0, query(1), json!("first")),
            Effect::new(1, query(2), json!("other")),
            Effect::new(2, query(1), json!("second")),
        ];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let mut matcher = Matcher::new(&capture);
        let target = capture.target.id.clone();
        assert_eq!(
            matcher.answer(&target, &query(1)).unwrap(),
            (0, json!("first"))
        );
        assert_eq!(
            matcher.answer(&target, &query(1)).unwrap(),
            (2, json!("second"))
        );
        assert_eq!(
            matcher.answer(&target, &query(2)).unwrap(),
            (1, json!("other"))
        );
        let error = matcher.answer(&target, &query(1)).unwrap_err();
        assert!(error.contains("SELECT * FROM todos"), "{error}");
        let unknown = OperationId::try_from("h99".to_owned()).unwrap();
        assert!(matcher.answer(&unknown, &query(1)).is_err());
    }

    /// Regression (step 12): pg's pool arms a 10 s idle timer inside the
    /// app's operation. It took the app's recorded 300 ms timer, and the
    /// app's own timer then never fired, so replay hung.
    #[test]
    fn a_timer_takes_only_a_recording_with_its_delay() {
        let timer = |delay_ms| Call::Timer { delay_ms };
        let effects = vec![Effect::new(
            0,
            timer(300),
            json!({ "ok": { "fired": true } }),
        )];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let mut matcher = Matcher::new(&capture);
        let target = capture.target.id.clone();
        let idle = matcher.answer(&target, &timer(10_000)).unwrap();
        assert_eq!(idle.1, json!({ "ok": { "fired": false } }));
        assert_eq!(
            matcher.answer(&target, &timer(300)).unwrap(),
            (0, json!({ "ok": { "fired": true } }))
        );
    }

    /// Regression (trial 9): a fix read `PAYMENTS_URL`, which the capture
    /// never read. Replay answered "not present", so the app failed with
    /// `different_failure` and the message did not name the new read.
    #[test]
    fn missing_timer_never_fires_and_missing_env_diverges() {
        let env = |name: &str| Call::Env { name: name.into() };
        let recorded = Effect::new(0, env("DATABASE_URL"), json!({ "ok": { "value": "x" } }));
        let capture = capture_with(
            http_input("GET", "/", Value::Null),
            vec![recorded],
            Value::Null,
        );
        let mut matcher = Matcher::new(&capture);
        let target = capture.target.id.clone();
        let timer = matcher
            .answer(&target, &Call::Timer { delay_ms: 5 })
            .unwrap();
        assert_eq!(timer.1, json!({ "ok": { "fired": false } }));
        let error = matcher.answer(&target, &env("PAYMENTS_URL")).unwrap_err();
        assert_eq!(error, "env PAYMENTS_URL");
        let mut seeded = Matcher::new(&capture);
        seeded.seeded = true;
        assert_eq!(
            seeded.answer(&target, &env("PAYMENTS_URL")).unwrap_err(),
            "env PAYMENTS_URL"
        );
        assert!(seeded.answer(&target, &env("DATABASE_URL")).is_ok());
    }

    /// Trial 21: a fix of a crash runs past the crash, and Fastify and pino
    /// read the clock when the response ends. The target repeats its latest
    /// clock value, or the latest of the capture. Others still diverge.
    #[test]
    fn a_crash_target_repeats_the_latest_clock_value() {
        let clock = |source: &str| Call::Clock {
            source: source.into(),
        };
        let effects = vec![Effect::new(0, clock("monotonic"), json!({"ok": 1}))];
        let mut capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let wall = Effect::new(0, clock("wall"), json!({"ok": 7}));
        capture.startup.effects.push(wall);
        let target = capture.target.id.clone();
        let startup = capture.startup.id.clone();
        let extra = |capture: &Capture| {
            let mut matcher = Matcher::new(capture);
            let first = matcher.answer(&target, &clock("monotonic")).map(|a| a.1);
            assert_eq!(first, Ok(json!({"ok": 1})));
            let more = matcher.answer(&target, &clock("monotonic")).map(|a| a.1);
            let wall = matcher.answer(&target, &clock("wall")).map(|a| a.1);
            let _ = matcher.answer(&startup, &clock("wall"));
            // The startup recorded no monotonic read (decision 260).
            let other = matcher.answer(&startup, &clock("monotonic")).is_err();
            (more, wall, other)
        };
        let (more, wall, _) = extra(&capture);
        assert!(more.is_err() && wall.is_err(), "not a crash: strict");
        capture.crash = Some(reproit_record::Crash {
            source: reproit_record::CrashSource::Crashed,
            kind: reproit_record::CrashKind::Unknown,
            memory_limit_bytes: None,
            peak_memory_bytes: None,
        });
        let (more, wall, startup_diverges) = extra(&capture);
        assert_eq!((more, wall), (Ok(json!({"ok": 1})), Ok(json!({"ok": 7}))));
        assert!(
            startup_diverges,
            "only the target takes a value of the capture"
        );
    }

    /// Trial 21 (decision 260): Fastify reads the clock and `Math.random` for
    /// each route that it adds, so a fix that adds a route reads more in the
    /// startup. Each draw takes its own API's recording, and a new read takes
    /// the latest clock value or seeded bytes. The target still diverges.
    #[test]
    fn a_new_startup_read_takes_a_stand_in() {
        let random = |bytes, api: &str| Call::Random {
            bytes,
            api: Some(api.into()),
        };
        let wall = Call::Clock {
            source: "wall".into(),
        };
        let mut capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        capture.startup.effects = vec![
            Effect::new(0, wall.clone(), json!({"ok": 5})),
            Effect::new(
                1,
                random(8, "Math.random"),
                json!({"ok": "0101010101010101"}),
            ),
        ];
        let (startup, target) = (capture.startup.id.clone(), capture.target.id.clone());
        let replay = |capture: &Capture| {
            let mut matcher = Matcher::new(capture);
            let mut answer = |op: &OperationId, call: &Call| matcher.answer(op, call);
            let token = answer(&startup, &random(12, "crypto.getRandomValues")).unwrap();
            let recorded = answer(&startup, &random(8, "Math.random")).unwrap();
            assert_eq!(recorded, (1, json!({"ok": "0101010101010101"})));
            let new = answer(&startup, &random(8, "Math.random")).unwrap();
            let monotonic = Call::Clock {
                source: "monotonic".into(),
            };
            assert!(answer(&startup, &monotonic).is_err(), "not the wall value");
            let clocks = [answer(&startup, &wall), answer(&startup, &wall)];
            assert_eq!(
                clocks.map(|c| c.unwrap()),
                [(0, json!({"ok": 5})), (u32::MAX, json!({"ok": 5}))]
            );
            assert!(answer(&startup, &random(65_537, "crypto.randomBytes")).is_err());
            assert_eq!(
                answer(&target, &random(8, "Math.random")).unwrap_err(),
                "random 8 bytes from Math.random"
            );
            assert_eq!(answer(&target, &wall).unwrap_err(), "clock wall");
            assert_eq!(
                matcher.startup_new, 4,
                "the failed draw counts, not the target"
            );
            (token.1, new.1)
        };
        let (token, new) = replay(&capture);
        assert_eq!(token["ok"].as_str().map(str::len), Some(24));
        assert_eq!(new["ok"].as_str().map(str::len), Some(16));
        assert_eq!(
            replay(&capture),
            (token.clone(), new),
            "the same in each replay"
        );
        capture.id = reproit_record::CaptureId::try_from("other".to_owned()).unwrap();
        assert_ne!(
            replay(&capture).0,
            token,
            "another capture draws other bytes"
        );
    }

    #[test]
    fn seeded_replay_repeats_the_latest_clock_value() {
        let clock = || Call::Clock {
            source: "monotonic".into(),
        };
        let effects = vec![
            Effect::new(0, clock(), json!({"ok": 1})),
            Effect::new(1, clock(), json!({"ok": 2})),
        ];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let target = capture.target.id.clone();
        let mut strict = Matcher::new(&capture);
        let _ = (
            strict.answer(&target, &clock()),
            strict.answer(&target, &clock()),
        );
        assert!(strict.answer(&target, &clock()).is_err());
        let mut seeded = Matcher::new(&capture);
        seeded.seeded = true;
        let extra = seeded.answer(&target, &clock()).unwrap();
        assert_eq!(extra.1, json!({"ok": 1}));
        let _ = seeded.answer(&target, &clock());
        assert_eq!(
            seeded.answer(&target, &clock()).unwrap().1,
            json!({"ok": 2})
        );
        let wall = Call::Clock {
            source: "wall".into(),
        };
        let error = seeded.answer(&target, &wall).unwrap_err();
        assert_eq!(error, "clock wall", "no recording of that clock");
    }

    /// Regression (trial 9): seeded replay of a race gave `diverged: clock
    /// wall`. A prefix signup failed and logged the error, which read the
    /// clock, so the message must name that operation.
    #[test]
    fn a_divergence_names_an_operation_that_is_not_the_target() {
        let mut capture = capture_with(http_input("GET", "/", Value::Null), vec![], Value::Null);
        let mut signup = capture.target.clone();
        signup.id = OperationId::try_from("h0".to_owned()).unwrap();
        signup.name = "POST /signup".into();
        capture.prefix.push(signup);
        capture.startup.name = "startup".into();
        let wall = Call::Clock {
            source: "wall".into(),
        };
        let (prefix, target) = (capture.prefix[0].id.clone(), capture.target.id.clone());
        let env = Call::Env {
            name: "PAYMENTS_URL".into(),
        };
        for seeded in [false, true] {
            let mut matcher = Matcher::new(&capture);
            matcher.seeded = seeded;
            let error = matcher.answer(&prefix, &wall).unwrap_err();
            assert_eq!(error, "h0 (POST /signup): clock wall");
            assert_eq!(matcher.answer(&target, &wall).unwrap_err(), "clock wall");
            let startup = matcher.answer(&OperationId::startup(), &env);
            assert_eq!(startup.unwrap_err(), "startup: env PAYMENTS_URL");
        }
    }

    /// Regression (trial 23): a fixed MongoDB query reached a read of
    /// `ENRICH_URL` that the failed request never made. The environment
    /// belongs to the process, so the value that the capture recorded in
    /// another operation answers it, in strict and seeded replay. Two
    /// different values answer nothing (decision 251).
    #[test]
    fn a_new_env_read_takes_the_value_recorded_elsewhere_in_the_process() {
        let env = |name: &str| Call::Env { name: name.into() };
        let url = json!({ "ok": { "value": "http://enrich" } });
        let mut capture = capture_with(http_input("POST", "/", Value::Null), vec![], Value::Null);
        let mut earlier = capture.target.clone();
        earlier.id = OperationId::try_from("h90".to_owned()).unwrap();
        earlier.effects = vec![Effect::new(0, env("ENRICH_URL"), url.clone())];
        capture.prefix.push(earlier.clone());
        let target = capture.target.id.clone();
        for seeded in [false, true] {
            let mut matcher = Matcher::new(&capture);
            matcher.seeded = seeded;
            let read = matcher.answer(&target, &env("ENRICH_URL")).unwrap();
            assert_eq!(read, (u32::MAX, url.clone()));
            let again = matcher.answer(&target, &env("ENRICH_URL")).unwrap();
            assert_eq!(again.1, url, "a second read takes it too");
            let other = matcher.answer(&target, &env("OTHER_URL")).unwrap_err();
            assert_eq!(other, "env OTHER_URL");
        }
        earlier.id = OperationId::try_from("h91".to_owned()).unwrap();
        let changed = json!({ "ok": { "value": "http://other" } });
        earlier.effects = vec![Effect::new(0, env("ENRICH_URL"), changed)];
        capture.prefix.push(earlier);
        let mut matcher = Matcher::new(&capture);
        let error = matcher.answer(&target, &env("ENRICH_URL")).unwrap_err();
        assert_eq!(error, "env ENRICH_URL", "two values: no answer");
    }

    /// Regression (trial 23): in replay the driver drew a 16-byte session ID
    /// that the recorded request had not drawn, and took the recorded 8
    /// bytes of an `ObjectId`. The SDK threw an app error, which gave
    /// `different_failure`, or `still_fails` when the recorded failure was
    /// an error in the same function. Now replay stops (decision 251).
    #[test]
    fn a_random_draw_of_another_length_diverges() {
        let random = |bytes, api: &str| Call::Random {
            bytes,
            api: Some(api.into()),
        };
        let effects = vec![Effect::new(0, random(8, "ObjectId"), json!({"ok": "00"}))];
        let capture = capture_with(http_input("POST", "/", Value::Null), effects, Value::Null);
        let target = capture.target.id.clone();
        for seeded in [false, true] {
            let mut matcher = Matcher::new(&capture);
            matcher.seeded = seeded;
            let error = matcher.answer(&target, &random(16, "crypto.getRandomValues"));
            let want = "random 16 bytes from crypto.getRandomValues, \
                        but the next recording is random 8 bytes from ObjectId";
            assert_eq!(error.unwrap_err(), want);
            assert_eq!(matcher.answer(&target, &random(8, "other")).unwrap().0, 0);
        }
    }

    #[test]
    fn divergence_names_the_nearest_difference() {
        let effects = vec![Effect::new(0, query(1), json!("x"))];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let mut matcher = Matcher::new(&capture);
        let error = matcher.answer(&capture.target.id, &query(2)).unwrap_err();
        assert!(error.contains("params[0]: recorded 1, now 2"), "{error}");
        // Trial 23: a field that the recording does not have is absent, not null.
        let filter = |filter: Value| Call::Database {
            system: System::Mongodb,
            sql: "{\"op\":\"find\"}".into(),
            params: vec![json!({ "filter": filter })],
        };
        let effects = vec![Effect::new(0, filter(json!({"address": "x"})), json!("x"))];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let mut matcher = Matcher::new(&capture);
        let error = matcher
            .answer(&capture.target.id, &filter(json!({"_id": 7})))
            .unwrap_err();
        assert!(
            error.contains("filter._id: recorded absent, now 7"),
            "{error}"
        );
    }

    /// A positional parameter masked by its column name holds a value the
    /// app made from recorded randomness. Replay sends the real value.
    #[test]
    fn a_masked_parameter_matches_any_string() {
        let mask = "redacted-0123456789abcdef0123456789abcdef";
        let insert = |code: Value, n: i64| Call::Database {
            system: System::Postgres,
            sql: "INSERT INTO t (reset_code, n) VALUES ($1, $2)".into(),
            params: vec![code, json!(n)],
        };
        let effects = vec![Effect::new(0, insert(json!(mask), 1), json!("ok"))];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let target = capture.target.id.clone();
        let mut matcher = Matcher::new(&capture);
        assert!(
            matcher.answer(&target, &insert(json!(7), 1)).is_err(),
            "a number"
        );
        assert!(
            matcher
                .answer(&target, &insert(json!("fydn42sv"), 2))
                .is_err()
        );
        let answer = matcher
            .answer(&target, &insert(json!("fydn42sv"), 1))
            .unwrap();
        assert_eq!(answer, (0, json!("ok")));
    }

    /// Regression: a time from the recorded clock that passes the Luhn
    /// check is a card by the owner's rule, so the recording holds a string
    /// mask where the app sends a number or its text. Replay sends the same
    /// time again and must not diverge. Another value beside it still must.
    #[test]
    fn a_masked_time_matches_in_parameters_arguments_and_request_bodies() {
        const STAMP: u64 = 1_796_315_793_713;
        let mask = json!("redacted-0123456789abcdef0123456789abcdef");
        let insert = |at: Value, n: i64| Call::Database {
            system: System::Postgres,
            sql: "INSERT INTO t (at, n) VALUES ($1, $2)".into(),
            params: vec![at, json!(n)],
        };
        let cache = |at: Value| Call::Cache {
            command: "SET".into(),
            args: vec![json!("seen"), at],
        };
        let post = |body: Value| Call::Http {
            method: "POST".into(),
            url: "http://hooks.test/log".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: Body::Json { value: body },
        };
        let effects = vec![
            Effect::new(0, insert(mask.clone(), 1), json!({"ok": {"rows": []}})),
            Effect::new(1, cache(mask.clone()), json!({"ok": "OK"})),
            Effect::new(
                2,
                post(json!({"at": mask, "text": mask})),
                json!({"ok": {}}),
            ),
        ];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let target = capture.target.id.clone();
        let mut matcher = Matcher::new(&capture);
        assert!(matcher.answer(&target, &insert(json!(STAMP), 2)).is_err());
        assert!(matcher.answer(&target, &insert(json!(true), 1)).is_err());
        assert_eq!(
            matcher.answer(&target, &insert(json!(STAMP), 1)).unwrap().0,
            0
        );
        assert_eq!(
            matcher
                .answer(&target, &cache(json!(STAMP.to_string())))
                .unwrap()
                .0,
            1
        );
        let other = post(json!({"at": STAMP, "text": STAMP.to_string(), "n": 1}));
        assert!(matcher.answer(&target, &other).is_err());
        let same = post(json!({"at": STAMP, "text": STAMP.to_string()}));
        assert_eq!(matcher.answer(&target, &same).unwrap().0, 2);
    }

    fn set(key: &str, text: &str) -> Call {
        let args = vec![json!(key), json!(text)];
        let command = "SET".into();
        Call::Cache { command, args }
    }

    /// A mask in cached JSON text matches any live value at its place: the
    /// app can write a hidden value that it did not get from a masked input.
    #[test]
    fn a_mask_in_cached_json_text_matches_any_live_value() {
        let mask = "redacted-0123456789abcdef0123456789abcdef";
        let recorded = format!(r#"{{"id":1,"name":"{mask}"}}"#);
        let effects = vec![Effect::new(0, set("mug:1", &recorded), json!({"ok": "OK"}))];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let target = capture.target.id.clone();
        let mut matcher = Matcher::new(&capture);
        let other_key = set("mug:2", r#"{"id":1,"name":"Mug"}"#);
        assert!(matcher.answer(&target, &other_key).is_err());
        let other_id = set("mug:1", r#"{"id":2,"name":"Mug"}"#);
        assert!(matcher.answer(&target, &other_id).is_err());
        let live = set("mug:1", r#"{"id":1,"name":"Mug"}"#);
        assert_eq!(matcher.answer(&target, &live).unwrap().0, 0);
    }

    /// Trial 11: seeded replay ran a changed cache write in the prefix live,
    /// then stopped at a later read. The first call that left the recording
    /// is the changed write, named with its operation.
    #[test]
    fn the_first_seeded_call_that_left_the_recording_is_named() {
        let effects = vec![
            Effect::new(0, query(1), json!({"ok": {"rows": []}})),
            Effect::new(1, set("mug:1", r#"{"name":"a"}"#), json!({"ok": "OK"})),
        ];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let live = |seq, call| SeededCall {
            operation_id: capture.target.id.clone(),
            seq,
            call,
            result: json!({"ok": "OK"}),
        };
        let same = [live(0, query(1)), live(1, set("mug:1", r#"{"name":"a"}"#))];
        assert_eq!(first_left(&capture, &same), None);
        let changed = [
            live(0, query(1)),
            live(1, set("mug:1", r#"{"name":"b"}"#)),
            live(2, query(1)),
        ];
        let left = first_left(&capture, &changed).unwrap();
        let unrecorded = left.unrecorded.unwrap();
        assert_eq!(unrecorded.call, set("mug:1", r#"{"name":"b"}"#));
        assert!(left.reason.contains("cache SET"), "{}", left.reason);
        assert!(
            left.reason.contains("nearest recording differs"),
            "{}",
            left.reason
        );
    }

    /// A MongoDB command holds its values as one JSON parameter. A value
    /// that a field rule masked inside it matches any live string there,
    /// and every other value still must match (step 15).
    #[test]
    fn a_mask_inside_a_mongodb_command_matches_any_live_value() {
        let find = |email: Value, limit: i64| Call::Database {
            system: System::Mongodb,
            sql: r#"{"collection":"users","db":"shop","op":"find"}"#.into(),
            params: vec![
                json!({"find": "users", "filter": {"email": {"$in": [email]}},
                "limit": limit}),
            ],
        };
        let mask = json!("redacted-0123456789abcdef0123456789abcdef");
        let effects = vec![Effect::new(0, find(mask, 1), json!({"ok": {"reply": {}}}))];
        let capture = capture_with(http_input("GET", "/", Value::Null), effects, Value::Null);
        let target = capture.target.id.clone();
        let mut matcher = Matcher::new(&capture);
        let live = json!("zoe@corpmail.io");
        assert!(matcher.answer(&target, &find(live.clone(), 2)).is_err());
        let answer = matcher.answer(&target, &find(live, 1)).unwrap();
        assert_eq!(answer, (0, json!({"ok": {"reply": {}}})));
    }

    /// Decision 240: a call pending at the crash gets no result, and a new
    /// timer of the target fires only when it ends before the crash.
    #[test]
    fn a_pending_call_never_answers_and_a_shorter_new_timer_fires() {
        let mut pending = Effect::new(0, query(3), Value::Null);
        pending.end = End::Missing { waited_ms: 5_000 };
        let capture = capture_with(
            http_input("GET", "/", Value::Null),
            vec![pending],
            Value::Null,
        );
        let target = capture.target.id.clone();
        let mut matcher = Matcher::new(&capture);
        let answer = matcher.answer(&target, &query(3)).unwrap();
        assert_eq!(answer, (0, json!({"pending": true})));
        let timer = |delay_ms| Call::Timer { delay_ms };
        let fired = (u32::MAX, json!({"ok": {"fired": true, "elapsed": true}}));
        let never = (u32::MAX, json!({"ok": {"fired": false}}));
        assert_eq!(matcher.answer(&target, &timer(1_000)).unwrap(), fired);
        assert_eq!(matcher.answer(&target, &timer(5_000)).unwrap(), never);
        // A retry loop spends the time to the crash, then waits.
        for _ in 0..3 {
            assert_eq!(matcher.answer(&target, &timer(1_000)).unwrap(), fired);
        }
        assert_eq!(matcher.answer(&target, &timer(1_000)).unwrap(), never);
        let other = OperationId::startup();
        assert_eq!(matcher.answer(&other, &timer(1_000)).unwrap(), never);
    }

    /// Decision 266: a crash target whose recording ends before the crash.
    /// Past its last recorded effect, a call that replay cannot serve ends the
    /// replay as the crash. Before it, a new call still diverges.
    #[test]
    fn a_crash_target_ends_where_its_recording_ends() {
        let get = |url: &str| Call::Http {
            method: "GET".into(),
            url: url.into(),
            headers: vec![],
            body: Body::Empty,
        };
        let effects = vec![Effect::new(0, query(1), json!({"ok": {"rows": []}}))];
        let mut capture = capture_with(http_input("POST", "/", Value::Null), effects, Value::Null);
        let target = capture.target.id.clone();
        let (partner, insert) = (get("http://partner.test/ok"), query(2));
        let ended = |matcher: &Matcher| matcher.ended().is_some();
        // Not a crash: every new call diverges, and nothing ends.
        let mut matcher = Matcher::new(&capture);
        assert!(matcher.answer(&target, &query(1)).is_ok());
        assert!(matcher.answer(&target, &partner).is_err());
        assert!(!ended(&matcher));
        capture.crash = Some(reproit_record::Crash {
            source: reproit_record::CrashSource::MemoryPressure,
            kind: reproit_record::CrashKind::OutOfMemory,
            memory_limit_bytes: Some(1 << 27),
            peak_memory_bytes: None,
        });
        // A new call before the recorded end diverges.
        let mut matcher = Matcher::new(&capture);
        assert!(matcher.answer(&target, &partner).is_err());
        assert!(!ended(&matcher));
        assert!(matcher.answer(&target, &query(1)).is_ok());
        // Strict replay leaves a seeded call to seeded replay.
        assert!(matcher.answer(&target, &insert).is_err());
        assert!(!ended(&matcher));
        // Past the end, a call that replay cannot serve is the crash.
        assert!(matcher.answer(&target, &partner).is_err());
        assert!(ended(&matcher));
        let at = matcher.ended();
        assert_eq!(at, Some((&target, "http GET http://partner.test/ok")));
        // Seeded replay runs the query live, which uses its recording.
        let mut matcher = Matcher::new(&capture);
        matcher.seeded = true;
        matcher.ran_live(&target, &query(3));
        assert!(matcher.answer(&target, &partner).is_err());
        assert!(!ended(&matcher), "the recorded query is not used yet");
        matcher.ran_live(&target, &query(1));
        assert!(matcher.answer(&target, &partner).is_err());
        assert!(ended(&matcher));
        // An answer fills in a call before the end, never one past it.
        let mut answered = Effect::new(1, partner.clone(), Value::Null);
        answered.end = End::Answer {
            result: json!({"ok": {"status": 200}}),
        };
        capture.target.effects.push(answered);
        let mut matcher = Matcher::new(&capture);
        assert!(matcher.answer(&target, &partner).is_ok());
        assert!(matcher.answer(&target, &query(1)).is_ok());
        let mut matcher = Matcher::new(&capture);
        assert!(matcher.answer(&target, &query(1)).is_ok());
        assert!(matcher.answer(&target, &partner).is_err());
        assert!(ended(&matcher));
        // A call with no end marks the crash (decision 240), so nothing ends.
        let mut pending = Effect::new(2, query(4), Value::Null);
        pending.end = End::Missing { waited_ms: 500 };
        capture.target.effects.push(pending);
        let mut matcher = Matcher::new(&capture);
        assert!(matcher.answer(&target, &query(1)).is_ok());
        assert!(matcher.answer(&target, &query(4)).is_ok());
        assert!(
            matcher
                .answer(&target, &get("http://partner.test/new"))
                .is_err()
        );
        assert!(!ended(&matcher));
    }
}
