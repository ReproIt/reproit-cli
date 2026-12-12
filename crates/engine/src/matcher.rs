//! Finds the recorded result for a live call: the earliest unused effect of the same
//! operation, kind, and call key. No match is a divergence: replay never uses a live system.

use std::collections::{HashMap, HashSet};

use reproit_record::{Body, Call, Capture, Effect, EffectKind, Operation, OperationId, Os};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::compare::{json_differences, shown};
use crate::redact::json_text::masked_text_matches;
use crate::redact::mask_match::{masked_free_text_matches, with_recorded_masks};
use crate::redact::{Redactor, is_masked};
use crate::serve::{Divergence, SeededCall, is_ordered_state_call};

#[derive(Default)]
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
    /// The system that recorded the capture, and the system of this replay (351).
    systems: (Option<Os>, Option<Os>),
}

struct Slot {
    effect: Effect,
    used: bool,
}

/// The target of a crash capture. A fix runs past the crash, where nothing was recorded,
/// so a new clock read there repeats the latest recorded clock value (decision 255).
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
        let after = CrashPoint::After { reached: None };
        let point =
            (capture.pending_wait_ms()).map_or(after, |left_ms| CrashPoint::Waits { left_ms });
        let id = capture.target.id.clone();
        let cut: HashSet<OperationId> = capture.replayability.cut().iter().cloned().collect();
        let failed = (capture.crash.is_some() || capture.cancelled()).then(|| id.clone());
        Matcher {
            operations,
            names,
            crash: (capture.crash.is_some() || matches!(point, CrashPoint::Waits { .. }))
                .then_some(CrashTarget { id, clocks, point }),
            seed: capture.id.to_string(),
            masker: crate::compare::masker(capture),
            cut,
            failed,
            systems: (capture.os, Os::HOST),
            ..Matcher::default()
        }
    }

    /// The recorded position and result for `call`, or the divergence reason. Seeded replay
    /// runs operations at once, so the reason names its operation: `h0 (POST /signup): clock wall`.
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
                (hex.map(|hex| (u32::MAX, json!({ "ok": hex })))).ok_or_else(|| call.summary())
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
            // The environment belongs to the process: a read that its operation did
            // not record takes the value that the capture recorded for the name
            // elsewhere, when all agree (decision 251). Another variable is no help,
            // except the name of the same fact on the recorded system (351).
            None if kind == EffectKind::Env => {
                let env = self.operations.values().flatten();
                let env = env.filter(|s| s.effect.kind() == kind);
                let recorded = |key: &String| env.clone().any(|s| s.effect.call_key == *key);
                let mut names = std::iter::once(key.clone()).chain(same_fact(call, self.systems));
                let key = names.find(recorded).unwrap_or(key);
                let mut reads = env.filter(|s| s.effect.call_key == key);
                let first = reads.next().map(|s| s.effect.result());
                let agree = first.filter(|f| reads.all(|s| s.effect.result() == *f));
                let value = agree.map(|v| (u32::MAX, v.clone()));
                // Past the end of a crash target, a new read is the crash too (333).
                value.ok_or_else(|| reach(crash, past, call))
            }
            // Past the last recorded effect of a crash target with no call
            // without an end, a call that replay cannot serve, also with an answer, is
            // the crash (decision 266). Seeded replay runs a seeded call.
            None => {
                let seeds = !self.seeded && call.runs_seeded();
                Err(reach(crash, past && !seeds, call) + &nearest_difference(call, slots))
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
        (self.past_cut.iter().find(other)).map(|(id, at)| (id, at.as_str()))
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

/// A call that replay cannot serve, past the last effect of a crash target
/// with no call without an end, is the crash (decision 266).
fn reach(crash: Option<&mut CrashTarget>, past: bool, call: &Call) -> String {
    if let Some(CrashPoint::After { reached }) = crash.map(|c| &mut c.point)
        && (reached.is_some() || past)
    {
        reached.get_or_insert_with(|| call.summary());
    }
    call.summary()
}

/// Env names that hold one fact under another name on each system: `(Unix, Windows)`.
/// `pg` reads `USER` on Unix and `USERNAME` on Windows when it loads (decision 351).
const SAME_FACT: [(&str, &str); 4] = [
    ("USER", "USERNAME"),
    ("HOME", "USERPROFILE"),
    ("TMPDIR", "TEMP"),
    ("TMPDIR", "TMP"),
];

/// The call keys of the names that hold the fact of the env read `call` in a capture of
/// the other system: none when both systems use one name, or when either is unknown.
fn same_fact(call: &Call, systems: (Option<Os>, Option<Os>)) -> Vec<String> {
    let windows = |os: Option<Os>| os.map(|os| os == Os::Windows);
    let (recorded, here) = (windows(systems.0), windows(systems.1));
    let (Call::Env { name }, Some(here)) = (call, here.filter(|h| recorded == Some(!h))) else {
        return Vec::new();
    };
    let names = SAME_FACT.iter().filter_map(|&(unix, windows)| match here {
        true if name == windows => Some(unix),
        false if name == unix => Some(windows),
        _ => None,
    });
    names
        .map(|name| Call::Env { name: name.into() }.key())
        .collect()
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

/// Seeded replay: the first live state call of a driven operation that the recording
/// does not hold. A later stop can come from it (trial 11: a changed cache write in the
/// prefix made a later read `incomplete`). An answered read is left out by design.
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

/// A recorded mask in a database parameter, a cache argument, or an outbound JSON body
/// matches any live value that redaction masks. The app can make the value from recorded
/// randomness, the recorded clock, or a constant, so replay holds the real value where the
/// recording holds its mask. Every other value must be equal, as the call key is recorded.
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
    (best.map(|(_, first)| format!(" (nearest recording differs at {first})"))).unwrap_or_default()
}

#[cfg(test)]
mod tests;
