//! Shrinks a capture while it still reproduces.
//!
//! Delta debugging removes parts and keeps a removal only when the replay
//! still gives the same failure. It works on the prefix operations and on the
//! JSON fields of the target body. The caller supplies the replay test and a
//! replay budget. A step whose replay diverges counts as "does not
//! reproduce", so it is rejected.

use reproit_record::{Capture, OperationKind};
use serde_json::Value;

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
    while current.len() >= 2 || (current.len() == 1 && chunks == 2) {
        let size = current.len().div_ceil(chunks).max(1);
        let mut reduced = false;
        for start in (0..current.len()).step_by(size) {
            if *budget == 0 {
                return current;
            }
            let complement: Vec<T> = current[..start]
                .iter()
                .chain(&current[(start + size).min(current.len())..])
                .cloned()
                .collect();
            *budget -= 1;
            if reproduces(&complement) {
                current = complement;
                chunks = chunks.saturating_sub(1).max(2);
                reduced = true;
                break;
            }
        }
        if !reduced {
            if size == 1 {
                break;
            }
            chunks = (chunks * 2).min(current.len());
        }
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

/// `value` without the fields at `pointers`.
pub fn without_fields(value: &Value, pointers: &[String]) -> Value {
    let mut copy = value.clone();
    for pointer in pointers {
        let Some((parent, key)) = pointer.rsplit_once('/') else {
            continue;
        };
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
    let mut kinds: Vec<&str> = capture
        .target
        .effects
        .iter()
        .map(|effect| effect.kind().as_str())
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    format!(
        "{}|{}|{}",
        capture.target.name,
        capture.target.outcome.status,
        kinds.join(",")
    )
}

/// Prefix operations that the minimizer may remove. Jobs whose parent stays
/// are kept with it by the caller, so only the driven kinds are listed.
pub fn removable_prefix(capture: &Capture) -> Vec<usize> {
    capture
        .prefix
        .iter()
        .enumerate()
        .filter(|(_, operation)| {
            matches!(
                operation.kind(),
                OperationKind::Http | OperationKind::Job | OperationKind::Cron
            )
        })
        .map(|(index, _)| index)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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
