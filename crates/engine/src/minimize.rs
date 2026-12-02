//! Shrinks a capture while it still reproduces.
//!
//! Delta debugging removes parts and keeps a removal only when the replay
//! still gives the same failure. It works on the prefix operations and on the
//! JSON fields of the target body. The caller supplies the replay test and a
//! replay budget. A step whose replay diverges counts as "does not
//! reproduce", so it is rejected.

use reproit_record::{Capture, Operation, OperationKind};
use serde_json::Value;
use std::collections::BTreeSet;

/// The smallest subset of `items` for which `reproduces` stays true, found
/// with delta debugging (complements only). Each call of `reproduces` uses one
/// unit of `budget`. When the budget runs out the best subset so far is
/// returned.
pub fn ddmin<T: Clone>(
    items: &[T],
    budget: &mut usize,
    reproduces: &mut dyn FnMut(&[T]) -> bool,
) -> Vec<T> {
    let mut current = items.to_vec();
    let mut chunks = 2_usize;
    'shrink: while current.len() >= 2 || (current.len() == 1 && chunks == 2) {
        let size = current.len().div_ceil(chunks).max(1);
        for start in (0..current.len()).step_by(size) {
            if *budget == 0 {
                return current;
            }
            let rest = &current[(start + size).min(current.len())..];
            let complement: Vec<T> = current[..start].iter().chain(rest).cloned().collect();
            *budget -= 1;
            if reproduces(&complement) {
                current = complement;
                chunks = chunks.saturating_sub(1).max(2);
                continue 'shrink;
            }
        }
        if size == 1 {
            break;
        }
        chunks = (chunks * 2).min(current.len());
    }
    current
}

/// JSON pointers to every field of `value` that can be removed: the object
/// members at any depth, deepest first.
pub fn removable_fields(value: &Value) -> Vec<String> {
    let mut pointers = Vec::new();
    collect_fields(value, "", &mut pointers);
    pointers.reverse();
    pointers
}

fn collect_fields(value: &Value, pointer: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let child_pointer = format!("{pointer}/{escaped}");
                out.push(child_pointer.clone());
                collect_fields(child, &child_pointer, out);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                collect_fields(child, &format!("{pointer}/{index}"), out);
            }
        }
        _ => {}
    }
}

pub fn without_fields(value: &Value, pointers: &[String]) -> Value {
    let mut copy = value.clone();
    for (parent, key) in pointers.iter().filter_map(|p| p.rsplit_once('/')) {
        let key = key.replace("~1", "/").replace("~0", "~");
        if let Some(Value::Object(map)) = copy.pointer_mut(parent) {
            map.remove(&key);
        }
    }
    copy
}

/// The success corpus keeps one capture per route, status, and the kinds of
/// effects the target made.
pub fn corpus_key(capture: &Capture) -> String {
    let target = &capture.target;
    let kinds: BTreeSet<&str> = target.effects.iter().map(|e| e.kind().as_str()).collect();
    let kinds = kinds.into_iter().collect::<Vec<_>>().join(",");
    format!("{}|{}|{kinds}", target.name, target.outcome.status)
}

/// Prefix operations the minimizer may remove: driven kinds, but no request
/// that overlapped the target, a possible half of a race (decision 128).
pub fn removable_prefix(capture: &Capture) -> Vec<usize> {
    let driven = [OperationKind::Http, OperationKind::Job, OperationKind::Cron];
    let target = capture.target.span;
    let apart = |op: &Operation| op.span.zip(target).is_none_or(|(a, b)| !a.overlaps(b));
    let ops = capture.prefix.iter().enumerate();
    ops.filter_map(|(i, op)| (driven.contains(&op.kind()) && apart(op)).then_some(i))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Regression (step 12): minimizing a kept race through strict replay
    /// dropped the concurrent order, so seeded replay gave `fixed` on
    /// unfixed code.
    #[test]
    fn a_request_that_overlapped_the_target_is_not_removable() {
        use crate::test_support::{capture_with, http_input};
        use reproit_record::Span;
        let mut capture = capture_with(
            http_input("POST", "/orders", json!(null)),
            vec![],
            json!(null),
        );
        capture.target.span = Some(Span {
            start_us: 100,
            end_us: 200,
        });
        for (id, start_us, end_us) in [("h0", 10, 20), ("h1", 150, 250), ("h2", 90, 101)] {
            let mut op = capture.target.clone();
            op.id = reproit_record::OperationId::try_from(id.to_owned()).unwrap();
            op.span = Some(Span { start_us, end_us });
            capture.prefix.push(op);
        }
        assert_eq!(removable_prefix(&capture), vec![0]);
    }

    #[test]
    fn ddmin_finds_the_needed_pair() {
        let items: Vec<u32> = (0..20).collect();
        let mut budget = 256;
        let mut calls = 0;
        let found = ddmin(&items, &mut budget, &mut |subset| {
            calls += 1;
            subset.contains(&3) && subset.contains(&17)
        });
        assert_eq!(found, [3, 17]);
        assert_eq!(256 - budget, calls);
    }

    #[test]
    fn ddmin_removes_everything_when_nothing_is_needed() {
        let mut budget = 256;
        assert_eq!(
            ddmin(&[1, 2, 3], &mut budget, &mut |_| true),
            Vec::<i32>::new()
        );
    }

    #[test]
    fn ddmin_runs_at_most_the_replay_limit() {
        use reproit_record::limits::MINIMIZER_REPLAYS;
        let items: Vec<u32> = (0..1_024).collect();
        let mut budget = MINIMIZER_REPLAYS;
        let mut replays = 0;
        // Nothing can be removed, so ddmin would try far more subsets.
        ddmin(&items, &mut budget, &mut |subset| {
            replays += 1;
            subset.len() == items.len()
        });
        assert_eq!((replays, budget), (MINIMIZER_REPLAYS, 0));
    }

    #[test]
    fn ddmin_stops_at_budget() {
        let items: Vec<u32> = (0..64).collect();
        let mut budget = 3;
        let found = ddmin(&items, &mut budget, &mut |subset| subset.contains(&5));
        assert_eq!(budget, 0);
        assert!(found.contains(&5));
    }

    #[test]
    fn body_fields_are_removed_by_pointer() {
        let value = json!({"title": "x", "meta": {"tags": ["a"], "a/b": 1}});
        let fields = removable_fields(&value);
        assert!(fields.contains(&"/meta/a~1b".to_owned()));
        let smaller = without_fields(&value, &["/meta/a~1b".into(), "/title".into()]);
        assert_eq!(smaller, json!({"meta": {"tags": ["a"]}}));
    }
}
