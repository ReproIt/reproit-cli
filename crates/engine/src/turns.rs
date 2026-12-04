//! Seeded replay: the order of the live database and cache calls of the
//! operations that replay drives (decisions 104 and 178).
//!
//! A recorded call has `at_us`, when the app got its result. That is not
//! always when the database ran it. Under load, the reply to one call can
//! come milliseconds after the replies to calls that the database ran later,
//! so the `at_us` order can hide a race. The first run uses the `at_us`
//! order. After a run, the live results correct the order for the next run:
//! - Equal calls change the state in the same way, so the operations that
//!   make them can change places. Each place goes to an operation whose
//!   recorded result is the live result there.
//! - A call whose result still differs moves one step, nearest first. It
//!   moves only before a call that was not yet done when it was sent, so the
//!   order is one that could have occurred.

use std::collections::{BTreeMap, HashMap, HashSet};

use reproit_record::{Operation, OperationId};
use serde_json::Value;

use crate::compare::json_differences;
use crate::redact::mask_match::matches_mask;
use crate::serve::{SeededCall, is_ordered_state_call};

/// The calls and groups that change place after one run, how many
/// positions a call can move, and the largest group of equal calls. They
/// bound the work for a capture with many calls.
const MOVES_PER_RUN: usize = 64;
const MOVE_SPAN: usize = 64;
const GROUP_CALLS: usize = 256;

/// Result fields that describe the server or the schema, not the state.
const SERVER_FIELDS: [&str; 3] = ["fields", "origins", "server_version_num"];

/// The order of the next seeded run, and what earlier runs taught.
#[derive(Debug, Default)]
pub struct Turns {
    calls: Vec<Turn>,
    /// Indexes into `calls`, in the order of the next run.
    order: Vec<usize>,
    /// The moves tried for each call, in the order `moves` gives them.
    tried: Vec<usize>,
}

#[derive(Debug)]
struct Turn {
    operation: OperationId,
    /// The position among the ordered state calls of the operation.
    index: usize,
    /// The earliest time the call can have been sent: the previous state
    /// call of the operation was done, or the operation started.
    sent_us: u64,
    at_us: u64,
    call: Value,
    /// The recorded result without `SERVER_FIELDS`.
    result: Value,
}

/// One move: the call at position `from` goes to position `to`.
#[derive(Clone, Copy, Debug)]
struct Move {
    from: usize,
    to: usize,
}

impl Turns {
    /// The recorded order. A capture without call times keeps no order.
    pub fn of(operations: &[&Operation]) -> Turns {
        let mut calls = Vec::new();
        for operation in operations {
            let mut sent_us = operation.span.map_or(0, |span| span.start_us);
            // An answered read has no recorded time: the app makes it live.
            let ordered =
                |e: &&reproit_record::Effect| is_ordered_state_call(&e.call) && !e.answered;
            let state = operation.effects.iter().filter(ordered);
            for (index, effect) in state.enumerate() {
                let Some(at_us) = effect.at_us else {
                    return Turns::default();
                };
                calls.push(Turn {
                    operation: operation.id.clone(),
                    index,
                    sent_us,
                    at_us,
                    call: serde_json::to_value(&effect.call).unwrap_or(Value::Null),
                    result: state_of(&effect.result),
                });
                sent_us = at_us;
            }
        }
        calls.sort_by_key(|turn| turn.at_us);
        let (order, tried) = ((0..calls.len()).collect(), vec![0; calls.len()]);
        Turns {
            calls,
            order,
            tried,
        }
    }

    /// The order for the gate: (operation, index among its state calls).
    pub fn order(&self) -> Vec<(OperationId, usize)> {
        let turn = |&i: &usize| (self.calls[i].operation.clone(), self.calls[i].index);
        self.order.iter().map(turn).collect()
    }

    /// Corrects the order with the live calls of the last run, for the next
    /// run. A call that the fix changed is not compared.
    pub fn learn(&mut self, live: &[SeededCall]) {
        let seen = self.seen(live);
        self.regroup(&seen);
        let differs = |n: &usize| {
            let value = seen[*n].as_ref();
            value.is_some_and(|value| !same(&self.calls[self.order[*n]].result, value))
        };
        let moved: Vec<usize> = (0..seen.len())
            .filter(differs)
            .map(|n| self.order[n])
            .collect();
        for call in moved.into_iter().take(MOVES_PER_RUN) {
            let Some(at) = self.order.iter().position(|&i| i == call) else {
                continue;
            };
            if let Some(Move { from, to }) = self.moves(at).get(self.tried[call]).copied() {
                let moved = self.order.remove(from);
                self.order.insert(to, moved);
            }
            self.tried[call] += 1;
        }
    }

    /// For each position of the run, the live result, when the live call
    /// there is the recorded call.
    fn seen(&self, live: &[SeededCall]) -> Vec<Option<Value>> {
        let mut counts: HashMap<&OperationId, usize> = HashMap::new();
        let mut live_calls = HashMap::new();
        for seeded in live.iter().filter(|s| is_ordered_state_call(&s.call)) {
            let index = counts.entry(&seeded.operation_id).or_default();
            live_calls.insert((&seeded.operation_id, *index), seeded);
            *index += 1;
        }
        let seen = |&i: &usize| {
            let turn = &self.calls[i];
            let seeded = live_calls.get(&(&turn.operation, turn.index))?;
            let call = serde_json::to_value(&seeded.call).unwrap_or(Value::Null);
            same(&turn.call, &call).then(|| state_of(&seeded.result))
        };
        self.order.iter().map(seen).collect()
    }

    /// Gives each position of a group of equal calls to an operation whose
    /// recorded result is the live result there. The state before each
    /// position stays the same, so each such operation gets its recorded
    /// result. A change to an order that could not have occurred is left.
    fn regroup(&mut self, seen: &[Option<Value>]) {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (n, _) in seen.iter().enumerate().filter(|(_, value)| value.is_some()) {
            let key = self.calls[self.order[n]].call.to_string();
            groups.entry(key).or_default().push(n);
        }
        let wrong = |n: &usize| {
            let value = seen[*n].as_ref();
            value.is_some_and(|value| !same(&self.calls[self.order[*n]].result, value))
        };
        let groups: Vec<Vec<usize>> = (groups.into_values())
            .filter(|p| (2..=GROUP_CALLS).contains(&p.len()) && p.iter().any(wrong))
            .take(MOVES_PER_RUN)
            .collect();
        for positions in groups {
            let mut free: Vec<usize> = positions.iter().map(|&n| self.order[n]).collect();
            let mut placed: Vec<Option<usize>> = Vec::with_capacity(positions.len());
            for &n in &positions {
                let fits = |i: &usize| {
                    seen[n]
                        .as_ref()
                        .is_some_and(|v| same(&self.calls[*i].result, v))
                };
                // The operation already there keeps its place when it fits.
                let here = Some(self.order[n]).filter(|i| free.contains(i) && fits(i));
                let pick = here.or_else(|| free.iter().copied().find(fits));
                free.retain(|i| Some(*i) != pick);
                placed.push(pick);
            }
            let mut rest = free.into_iter();
            let mut order = self.order.clone();
            for (&n, pick) in positions.iter().zip(placed) {
                order[n] = pick.or_else(|| rest.next()).unwrap_or(order[n]);
            }
            if self.possible(&order) {
                self.order = order;
            }
        }
    }

    /// True when the order could have occurred: each operation's calls are
    /// in its own order, and each call comes after only calls that were
    /// sent before it was done. A later operation never comes first, so the
    /// gate does not wait for an operation that replay has not started.
    fn possible(&self, order: &[usize]) -> bool {
        let mut next: HashMap<&OperationId, usize> = HashMap::new();
        let mut sent_us = 0;
        order.iter().all(|&i| {
            let turn = &self.calls[i];
            let expected = next.entry(&turn.operation).or_default();
            let fits = *expected == turn.index && sent_us <= turn.at_us;
            *expected += 1;
            sent_us = sent_us.max(turn.sent_us);
            fits
        })
    }

    /// The moves for the call at position `at`, nearest first, alternating
    /// between the call going earlier and a later call coming before it.
    fn moves(&self, at: usize) -> Vec<Move> {
        let turn = |position: usize| &self.calls[self.order[position]];
        let this = turn(at);
        let mut earlier = Vec::new();
        for to in (at.saturating_sub(MOVE_SPAN)..at).rev() {
            let other = turn(to);
            // It cannot pass its own operation, nor a call done before it was sent.
            if other.operation == this.operation || this.sent_us >= other.at_us {
                break;
            }
            earlier.push(Move { from: at, to });
        }
        let mut later = Vec::new();
        let mut passed = HashSet::from([&this.operation]);
        let mut done_us = this.at_us;
        for from in at + 1..self.order.len().min(at + 1 + MOVE_SPAN) {
            let other = turn(from);
            // Only the next call of an operation can come first, and only when
            // it was sent before every call it passes was done.
            if passed.insert(&other.operation) && other.sent_us < done_us {
                later.push(Move { from, to: at });
            }
            done_us = done_us.min(other.at_us);
        }
        let mut moves = Vec::with_capacity(earlier.len() + later.len());
        for step in 0..earlier.len().max(later.len()) {
            moves.extend(earlier.get(step).copied());
            moves.extend(later.get(step).copied());
        }
        moves
    }
}

/// A result without the fields that a new server changes.
pub(crate) fn state_of(result: &Value) -> Value {
    let mut result = result.clone();
    if let Some(ok) = result.get_mut("ok").and_then(Value::as_object_mut) {
        for field in SERVER_FIELDS {
            ok.remove(field);
        }
    }
    result
}

/// Equal, where a recorded mask matches any value that redaction masks
/// (`matches_mask`) and a missing field is null.
fn same(recorded: &Value, live: &Value) -> bool {
    let mut differences = Vec::new();
    json_differences("$", Some(recorded), Some(live), &mut differences);
    differences
        .iter()
        .all(|(_, left, right)| match (left, right) {
            (Some(mask), Some(now)) if matches_mask(mask, now, None) => true,
            _ => left.unwrap_or(&Value::Null) == right.unwrap_or(&Value::Null),
        })
}

#[cfg(test)]
mod tests {
    use reproit_record::limits::SEEDED_RUNS;
    use reproit_record::{Call, Effect, Span, System};
    use serde_json::json;

    use super::*;
    use crate::test_support::{capture_with, http_input};

    const READ: &str = "SELECT stock FROM items WHERE id = $1";
    const TAKE: &str = "UPDATE items SET stock = stock - 1 WHERE id = $1 RETURNING stock";

    fn query(sql: &str) -> Call {
        let (sql, params) = (sql.into(), vec![json!(1)]);
        Call::Database {
            system: System::Postgres,
            sql,
            params,
        }
    }

    fn rows(stock: i64) -> Value {
        json!({"ok": {"rows": [{"stock": stock}], "server_version_num": 170_000}})
    }

    fn id(text: &str) -> OperationId {
        OperationId::try_from(text.to_owned()).unwrap()
    }

    /// An order that reads the stock, then takes one: the stock each call
    /// saw, and when the app got each reply.
    fn order(name: &str, seen: [i64; 2], at_us: [u64; 2]) -> Operation {
        let input = http_input("POST", "/orders", Value::Null);
        let mut operation = capture_with(input, vec![], Value::Null).target;
        operation.id = id(name);
        operation.span = Some(Span {
            start_us: 0,
            end_us: 100,
        });
        let calls = [READ, TAKE].into_iter().zip(seen).zip(at_us);
        for (seq, ((sql, stock), at)) in (0u32..).zip(calls) {
            let mut effect = Effect::new(seq, query(sql), rows(stock));
            effect.at_us = Some(at);
            operation.effects.push(effect);
        }
        operation
    }

    /// The app and a database with `stock`, one call at a time in `order`,
    /// as the gate runs them. An order that read no stock does not take one.
    /// Gives the live calls, and true when t took the stock below 0.
    fn run(mut stock: i64, order: &[(OperationId, usize)]) -> (Vec<SeededCall>, bool) {
        let (mut live, mut failed) = (Vec::new(), false);
        let mut read: HashMap<OperationId, i64> = HashMap::new();
        for (operation, index) in order {
            let sql = match index {
                0 => READ,
                _ if read[operation] < 1 => continue,
                _ => {
                    stock -= 1;
                    failed |= stock < 0 && operation.as_str() == "ht";
                    TAKE
                }
            };
            read.entry(operation.clone()).or_insert(stock);
            live.push(SeededCall {
                operation_id: operation.clone(),
                seq: u32::try_from(*index).unwrap(),
                call: query(sql),
                result: rows(stock),
            });
        }
        (live, failed)
    }

    /// The run in which t fails, when seeded replay learns after each run.
    fn failing_run(stock: i64, operations: &[Operation]) -> Option<usize> {
        let mut turns = Turns::of(&operations.iter().collect::<Vec<_>>());
        for run_number in 1..=SEEDED_RUNS {
            let (live, failed) = run(stock, &turns.order());
            if failed {
                return Some(run_number);
            }
            turns.learn(&live);
        }
        None
    }

    /// Regression (the race test on a loaded host): the database took the
    /// stock for a, b, c, then t, so t saw -1 and failed. The reply to b came
    /// last, so the `at_us` order put t third, and all 20 runs gave `fixed`.
    /// The live results of run 1 give the takes their recorded places.
    #[test]
    fn takes_whose_replies_came_out_of_order_get_their_places() {
        let operations = [
            order("ha", [3, 2], [10, 20]),
            order("hb", [3, 1], [11, 40]),
            order("hc", [3, 0], [12, 21]),
            order("ht", [3, -1], [13, 22]),
        ];
        assert_eq!(failing_run(3, &operations), Some(2));
    }

    /// t read the stock before a took the last one, but the reply to t's
    /// read came after a's take. The read moves before the take.
    #[test]
    fn a_read_whose_reply_came_after_a_write_moves_before_it() {
        let operations = [
            order("ha", [1, 0], [10, 20]),
            order("ht", [1, -1], [21, 30]),
        ];
        assert_eq!(failing_run(1, &operations), Some(2));
    }

    #[test]
    fn a_call_moves_only_before_calls_not_done_when_it_was_sent() {
        // b sent its take after t's take was done, so b's take never moves
        // before t's. b's read can, because b started before t's take was done.
        let operations = [order("hb", [2, 1], [25, 30]), order("ht", [3, 2], [11, 20])];
        let turns = Turns::of(&operations.iter().collect::<Vec<_>>());
        let names: Vec<String> = (turns.order().into_iter())
            .map(|(operation, index)| format!("{operation}{index}"))
            .collect();
        assert_eq!(names, ["ht0", "ht1", "hb0", "hb1"]);
        assert!(turns.moves(3).is_empty());
        let moves: Vec<(usize, usize)> = turns.moves(1).iter().map(|m| (m.from, m.to)).collect();
        assert_eq!(
            moves,
            [(2, 1)],
            "b's read comes first, and b's take cannot pass it"
        );
        assert!(turns.possible(&[0, 2, 1, 3]));
        assert!(
            !turns.possible(&[0, 2, 3, 1]),
            "b's take was sent after t's was done"
        );
        assert!(!turns.possible(&[1, 0, 2, 3]), "t's take before t's read");
    }

    #[test]
    fn server_fields_masks_and_changed_calls_do_not_differ() {
        let mask = format!("redacted-{}", "0".repeat(32));
        assert!(crate::redact::is_masked(&mask));
        let recorded = json!({"ok": {"rows": [{"email": mask}], "fields": [{"dataTypeID": 1}]}});
        let mut operation = order("ha", [3, 2], [10, 20]);
        operation.effects[0].result = recorded;
        let turns = Turns::of(&[&operation]);
        let live = |call: Call, result: Value| SeededCall {
            operation_id: id("ha"),
            seq: 0,
            call,
            result,
        };
        let new_server =
            json!({"ok": {"rows": [{"email": "a@b.example"}], "server_version_num": 1}});
        let seen = turns.seen(&[live(query(READ), new_server)]);
        assert!(same(&turns.calls[0].result, seen[0].as_ref().unwrap()));
        // A time that passes the Luhn check was masked as a card: the live
        // number is the same value, and a number that is not a card is not.
        let at = |value: Value| json!({"ok": {"rows": [{"at": value}]}});
        assert!(same(&at(json!(mask)), &at(json!(1_796_315_793_713_u64))));
        assert!(!same(&at(json!(mask)), &at(json!(1_796_315_793_714_u64))));
        let seen = turns.seen(&[live(query(READ), json!({"ok": {"rows": []}}))]);
        assert!(!same(&turns.calls[0].result, seen[0].as_ref().unwrap()));
        let seen = turns.seen(&[live(query(TAKE), json!({"ok": {"rows": []}}))]);
        assert_eq!(
            seen[0], None,
            "the fix changed the call, so it is not compared"
        );
    }
}
