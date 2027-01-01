//! Replay matching. Pure and deterministic: a call takes the first unused recorded effect with
//! its key, in recorded order, so the result never depends on thread timing.

use std::collections::{BTreeMap, BTreeSet};

use reproit_capsule::Known;
use reproit_proxy::{
    MSSQL_JDBC_PING, Replayed, TxStatement, pg_frame, rolls_back_and_chains, schema_answer,
    session_set,
};
use reproit_record::{
    Answer, Body, Call, CallKey, Capture, Effect, MssqlCell, MssqlKind, MssqlType, PgStep, Reply,
    call_template,
};
use serde::Serialize;
use sha1::{Digest, Sha1};

use crate::matcher_tx::TxMatches;
use crate::{TxEquivalent, matcher_kafka, portable};

/// Where replay is relative to the replayed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Before the replayed request starts: calls match `boot`.
    Boot,
    /// While the replayed request runs: calls match `effects`.
    Op,
    /// After the replayed request ends: calls still match `effects`, and a miss is no divergence.
    Ended,
}

/// A call with its key, as it appears in a divergence report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeyedCall {
    pub key: CallKey,
    pub call: Call,
}

/// The result of one lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    Hit(Replayed),
    /// No reply. `expected` is the first unused effect of the same protocol in the phase list.
    Miss {
        expected: Option<Box<KeyedCall>>,
        /// The number of `expected` in the capture, from 1, with the startup calls first.
        at_call: Option<usize>,
    },
}

/// Tracks which recorded effects replay has used.
#[derive(Clone, Debug)]
pub(crate) struct Matcher {
    /// Its calls have the form of [`Known::comparable`], and the keys of that form.
    capture: Capture,
    known: Known,
    /// The recorded key of each comparable one, which `show` prints and `--answer` takes.
    recorded_keys: BTreeMap<CallKey, CallKey>,
    answers: BTreeMap<CallKey, Answer>,
    boot_used: Vec<bool>,
    effects_used: Vec<bool>,
    /// The Kafka records that replay has matched, at startup and after it.
    boot_records: matcher_kafka::Taken,
    effect_records: matcher_kafka::Taken,
    answers_hit: BTreeSet<CallKey>,
    /// The schema of a `SET search_path` that replay answered without a recording.
    schema: Option<String>,
    tx: TxMatches,
    /// The capture was exported, so its calls hold placeholders.
    portable: bool,
}

impl Matcher {
    #[must_use]
    pub fn new(mut capture: Capture, answers: BTreeMap<CallKey, Answer>, portable: bool) -> Self {
        // An `--answer` replaces an answer that the capture holds for the same key.
        let mut all = capture.parsed_answers();
        all.extend(answers);
        let known = Known::of(&capture);
        let (mut recorded_keys, mut comparable_keys) = (BTreeMap::new(), BTreeMap::new());
        let effects = capture.boot.iter_mut().chain(&mut capture.effects);
        for effect in effects.chain(&mut capture.support) {
            effect.call = known.comparable(&effect.call);
            let recorded = std::mem::replace(&mut effect.key, effect.call.key());
            recorded_keys.entry(effect.key.clone()).or_insert_with(|| recorded.clone());
            comparable_keys.insert(recorded, effect.key.clone());
        }
        let comparable = |key: CallKey| comparable_keys.get(&key).cloned().unwrap_or(key);
        let all = all.into_iter().map(|(key, answer)| (comparable(key), answer)).collect();
        Self {
            known,
            recorded_keys,
            boot_used: vec![false; capture.boot.len()],
            effects_used: vec![false; capture.effects.len()],
            answers_hit: BTreeSet::new(),
            boot_records: matcher_kafka::Taken::new(),
            effect_records: matcher_kafka::Taken::new(),
            schema: None,
            tx: TxMatches::of(&capture),
            portable,
            capture,
            answers: all,
        }
    }

    /// The reply for `call` in `phase`, in protocol order: an `--answer`, the first unused
    /// effect of the phase list, a reusable support effect, then a call that a fresh process
    /// sends in another form or in addition.
    ///
    /// `call` has the form of [`Self::comparable`].
    pub fn lookup(&mut self, phase: Phase, call: &Call) -> Lookup {
        self.tx.see(call);
        let key = call.key();
        if let Some(answer) = self.answers.get(&key) {
            self.answers_hit.insert(key);
            return Lookup::Hit(Replayed::Answer(answer.clone()));
        }
        let (list, used, taken) = match phase {
            Phase::Boot => (&self.capture.boot, &mut self.boot_used, &mut self.boot_records),
            Phase::Op | Phase::Ended => {
                (&self.capture.effects, &mut self.effects_used, &mut self.effect_records)
            }
        };
        if let Call::Kafka { records } = call {
            return match matcher_kafka::lookup(list, used, taken, &key, records) {
                Some(reply) => Lookup::Hit(reply),
                None => self.miss(phase, call),
            };
        }
        // A Parse and a Bind of one statement have the same key, but each needs its own reply.
        let messages = call.messages();
        let same_messages = |e: &Effect| {
            let recorded = e.call.messages();
            recorded == messages || recorded.is_empty()
        };
        let mut unused = list.iter().zip(used.iter());
        let found = unused.position(|(e, used)| !*used && e.key == key && same_messages(e));
        if let Some(index) = found {
            used[index] = true;
            return Lookup::Hit(Replayed::Recorded(list[index].reply.clone()));
        }
        // The reply to the same messages, or one of a capture that did not record the messages.
        let support = |messages: &[&str]| {
            let mut all = self.capture.support.iter();
            all.find(|e| e.key == key && e.call.messages() == messages)
        };
        if let Some(effect) = support(&messages).or_else(|| support(&[])) {
            return Lookup::Hit(Replayed::Recorded(effect.reply.clone()));
        }
        if let Some(index) = (0..list.len()).find(|&i| !used[i] && list[i].key == key) {
            used[index] = true;
            return Lookup::Hit(Replayed::Recorded(list[index].reply.clone()));
        }
        if let Some(sha) = eval_sha1(call)
            && let Some(index) =
                (0..list.len()).find(|&i| !used[i] && ran_script(&list[i], call, &sha))
        {
            used[index] = true;
            return Lookup::Hit(Replayed::Recorded(list[index].reply.clone()));
        }
        // The recorded connection can have prepared a statement in an earlier request, which a
        // fresh replay process does now. The proxy fits the reply to the messages of the app.
        if let Some(run) = without_parse(call) {
            let key = run.key();
            let same = |e: &Effect| without_parse(&e.call).is_some_and(|run| run.key() == key);
            if let Some(index) = (0..list.len()).find(|&i| !used[i] && same(&list[i])) {
                used[index] = true;
                return Lookup::Hit(Replayed::Recorded(list[index].reply.clone()));
            }
        }
        if self.portable
            && let Some(reply) = portable::find(list, used, &self.capture.support, call)
        {
            return Lookup::Hit(Replayed::Recorded(reply));
        }
        if let Some(reply) = self.tx.find(list, used, &self.capture.support, call) {
            return Lookup::Hit(Replayed::Recorded(reply));
        }
        // A fresh replay process can open and roll back a transaction that the warm recorded
        // connection did not (`SQLAlchemy` checks settings in one when it connects). A plain
        // BEGIN or ROLLBACK returns no data, so its recorded reply serves it again.
        let tx = TxStatement::of(call);
        if matches!(tx, Some(TxStatement::Begin | TxStatement::Rollback))
            && let Some(effect) = list.iter().find(|e| e.key == key)
        {
            return Lookup::Hit(Replayed::Recorded(effect.reply.clone()));
        }
        // The capture can hold none: a dropped `sqlx` transaction rolls back after the op ended,
        // and `SQLAlchemy` with psycopg looks up `hstore` inside a savepoint when it connects.
        let tx = tx.filter(|_| !rolls_back_and_chains(call));
        if let Some(answer) = tx.and_then(made_up_tx_answer) {
            return Lookup::Hit(Replayed::Answer(answer));
        }
        // A `SET` stays with the op that sent it, unless it holds no request value. The fresh
        // process can send one that the recorded connection got before, for example in a pool hook.
        // When the op itself sets the same name, the value differs, and that is a divergence.
        if let Some(set) = session_set(call).filter(|set| !set.changes_transaction()) {
            let mut unused = list.iter().zip(used.iter()).filter(|(_, used)| !**used);
            let differs = unused.any(|(e, _)| {
                session_set(&e.call).is_some_and(|e| e.names.iter().any(|n| set.names.contains(n)))
            });
            if !differs {
                self.schema = set.schema.or(self.schema.take());
                return Lookup::Hit(Replayed::Answer(set.answer));
            }
        }
        // A pool checks a connection at moments that depend on time, so record can miss it.
        if matches!(call, Call::Mssql { kind: MssqlKind::Batch, sql, .. } if sql == MSSQL_JDBC_PING)
        {
            return Lookup::Hit(Replayed::Answer(Answer::MssqlRows {
                columns: vec![String::new()],
                types: vec![MssqlType::Int],
                rows: vec![vec![MssqlCell::Int(1)]],
            }));
        }
        if let Some(answer) = self.schema.as_deref().and_then(|name| schema_answer(call, name)) {
            return Lookup::Hit(Replayed::Answer(answer));
        }
        self.miss(phase, call)
    }

    /// The miss for `call`, with the first unused effect of its protocol in the phase list.
    fn miss(&self, phase: Phase, call: &Call) -> Lookup {
        let (list, used) = match phase {
            Phase::Boot => (&self.capture.boot, &self.boot_used),
            Phase::Op | Phase::Ended => (&self.capture.effects, &self.effects_used),
        };
        let protocol = call.protocol();
        let index = (0..list.len()).find(|&i| !used[i] && list[i].call.protocol() == protocol);
        let expected = index.map(|i| Box::new(self.recorded(&list[i])));
        let before = if phase == Phase::Boot { 0 } else { self.capture.boot.len() };
        Lookup::Miss { expected, at_call: index.map(|i| before + i + 1) }
    }

    /// The recorded op-phase effects that replay never used, in recorded order.
    #[must_use]
    pub fn unused_effects(&self) -> Vec<KeyedCall> {
        let pairs = self.capture.effects.iter().zip(&self.effects_used).enumerate();
        pairs
            .filter(|(_, (_, used))| !**used)
            .map(|(index, (e, _))| {
                // A Kafka call that replay made in part is missing only its other records.
                matcher_kafka::rest(e, index, &self.effect_records)
                    .map_or_else(|| self.recorded(e), |call| KeyedCall { key: call.key(), call })
            })
            .collect()
    }

    /// True when the app made every recorded call, but for the checks of a pooled connection.
    #[must_use]
    pub fn all_effects_used(&self) -> bool {
        let mut pairs = self.capture.effects.iter().zip(&self.effects_used);
        pairs.all(|(effect, used)| *used || is_connection_check(effect))
    }

    /// How many calls replay served from the capture's effects or from an answer.
    #[must_use]
    pub fn calls_served(&self) -> usize {
        let used = self.effects_used.iter().enumerate();
        let started = |i| self.effect_records.range((i, 0)..=(i, usize::MAX)).next().is_some();
        used.filter(|&(i, used)| *used || started(i)).count() + self.answers_hit.len()
    }

    #[must_use]
    pub fn tx_equivalents(&self) -> &[TxEquivalent] {
        &self.tx.pairs
    }

    /// From now on, a `BEGIN` without modes is not equal to one that names the usual ones.
    pub fn tx_defaults_changed(&mut self) {
        self.tx.other_defaults = true;
    }

    /// The keys of answers that no call matched.
    #[must_use]
    pub fn unmatched_answers(&self) -> Vec<CallKey> {
        let unmatched = self.answers.keys().filter(|key| !self.answers_hit.contains(*key));
        unmatched.map(|key| self.recorded_key(key)).collect()
    }

    /// The app can send a secret that it read from a store, or the placeholder that it got in the
    /// redacted request. In this form both are the placeholder.
    #[must_use]
    pub fn comparable(&self, call: &Call) -> Call {
        self.known.comparable(call)
    }

    fn recorded_key(&self, key: &CallKey) -> CallKey {
        self.recorded_keys.get(key).unwrap_or(key).clone()
    }

    fn recorded(&self, effect: &Effect) -> KeyedCall {
        KeyedCall { key: self.recorded_key(&effect.key), call: effect.call.clone() }
    }

    /// The `reproit` command that gives replay a reply for `key`.
    #[must_use]
    pub fn answer_command(&self, key: &CallKey) -> String {
        format!("reproit {} --answer {key} answer.json", self.capture.id)
    }

    /// The one-step `reproit` command with a minimal reply for `call` in its protocol.
    #[must_use]
    pub fn answer_template_command(&self, call: &Call) -> String {
        let (key, template) = (call.key(), call_template(call));
        format!("reproit {} --answer '{key}={template}'", self.capture.id)
    }
}

/// The answer to a transaction statement that is safe to answer without a recorded reply.
fn made_up_tx_answer(tx: TxStatement) -> Option<Answer> {
    let command = match tx {
        TxStatement::Rollback => "ROLLBACK",
        TxStatement::Savepoint => "SAVEPOINT",
        TxStatement::Release => "RELEASE",
        _ => return None,
    };
    let (columns, types, rows) = (vec![], vec![], vec![]);
    Some(Answer::Rows { columns, types, rows, command: command.to_owned() })
}

/// The runs of a Postgres call, without the Parse of each statement that it also runs. `None` for a
/// call that runs nothing.
pub(crate) fn without_parse(call: &Call) -> Option<Call> {
    let Call::Postgres { steps } = call else { return None };
    let parses = |(at, step): (usize, &PgStep)| {
        let next = steps.get(at + 1);
        let run = next.is_some_and(|next| next.execute && next.sql == step.sql);
        !step.execute && step.params.is_empty() && run
    };
    let kept = steps.iter().enumerate().filter(|&step| !parses(step));
    let runs: Vec<PgStep> = kept.map(|(_, step)| step.clone()).collect();
    runs.iter().any(|step| step.execute).then_some(Call::Postgres { steps: runs })
}

/// The name of a Redis script in `EVALSHA`: its SHA-1.
#[must_use]
pub fn script_sha1(text: &[u8]) -> String {
    hex::encode(Sha1::digest(text))
}

/// The SHA-1 of the script of an `EVAL` call.
pub(crate) fn eval_sha1(call: &Call) -> Option<String> {
    let Call::Redis { args } = call else { return None };
    let [name, script, ..] = args.as_slice() else { return None };
    let is_eval = name.to_bytes().ok()?.eq_ignore_ascii_case(b"EVAL");
    is_eval.then(|| script.to_bytes().ok().map(|text| script_sha1(&text)))?
}

/// True when `effect` is an `EVALSHA` that ran the script `sha` with the arguments of `eval`.
/// ioredis sends `EVAL` first on each connection and `EVALSHA` after that, so a warm recorded
/// connection and a fresh replay process differ. A `NOSCRIPT` reply means that nothing ran.
fn ran_script(effect: &Effect, eval: &Call, sha: &str) -> bool {
    let (Call::Redis { args }, Call::Redis { args: eval }) = (&effect.call, eval) else {
        return false;
    };
    let is = |i: usize, want: &str| {
        let arg = args.get(i).and_then(|arg| arg.to_bytes().ok());
        arg.is_some_and(|arg| arg.eq_ignore_ascii_case(want.as_bytes()))
    };
    let missing = matches!(&effect.reply, Reply::Redis { wire }
        if wire.to_bytes().is_ok_and(|wire| wire.starts_with(b"-NOSCRIPT")));
    is(0, "EVALSHA") && is(1, sha) && args.get(2..) == eval.get(2..) && !missing
}

/// True for a round trip that tells the app nothing but that the connection works. A pool sends one
/// before it uses a connection again, so a process that just started does not send it. An error in
/// the recorded reply does tell something.
pub(crate) fn is_connection_check(effect: &Effect) -> bool {
    let (Call::Postgres { steps }, Reply::Postgres { wire }) = (&effect.call, &effect.reply) else {
        return false;
    };
    let empty = |sql: &str| {
        let sql = sql.trim().trim_end_matches(';').trim_end();
        ["", "BEGIN", "SELECT 1"].iter().any(|check| sql.eq_ignore_ascii_case(check))
    };
    !steps.is_empty()
        && steps.iter().all(|step| step.params.is_empty() && empty(&step.sql))
        && !holds_error(wire)
}

/// Also true for no reply, and for bytes that are no whole Postgres messages.
fn holds_error(wire: &Body) -> bool {
    let Ok(bytes) = wire.to_bytes() else { return true };
    let mut rest = &bytes[..];
    if rest.is_empty() {
        return true;
    }
    while !rest.is_empty() {
        match pg_frame(rest) {
            Ok(Some((frame, used))) if frame.tag != b'E' => rest = &rest[used..],
            _ => return true,
        }
    }
    false
}
