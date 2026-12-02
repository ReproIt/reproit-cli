//! Shrinks a capture before it is kept: delta debugging on the prefix
//! operations, then on the JSON fields of the target body. A step is kept
//! only when replay still gives the verdict the check must hold
//! (`still_fails` for a failure, `same` for a success), so a step that makes
//! replay diverge is rejected. The replay budget is `MINIMIZER_REPLAYS`,
//! shared with the search for the random values a check needs.

use std::collections::HashSet;

use reproit_engine::minimize::{ddmin, removable_fields, removable_prefix, without_fields};
use reproit_record::{Body, Capture, Input, Operation, OperationId, Verdict};
use serde_json::Value;

use crate::app::Replay;
use crate::error::CliError;

/// `budget` is what is left of `MINIMIZER_REPLAYS` for this capture.
pub fn shrink(
    replay: &Replay,
    capture: &Capture,
    holds: Verdict,
    budget: &mut usize,
) -> Result<Capture, CliError> {
    let mut failure: Option<CliError> = None;
    let mut reproduces = |candidate: &Capture| match replay.run(candidate, None) {
        Ok((_, comparison, _)) => comparison.verdict == holds,
        Err(error) => {
            failure.get_or_insert(error);
            false
        }
    };
    let indices = removable_prefix(capture);
    let kept_indices = ddmin(&indices, budget, &mut |subset| {
        reproduces(&with_prefix(capture, &indices, subset))
    });
    let mut smaller = with_prefix(capture, &indices, &kept_indices);
    if let Input::Http {
        body: Body::Json { value },
        ..
    } = &smaller.target.input
    {
        let original = value.clone();
        let fields = removable_fields(&original);
        let kept_fields = ddmin(&fields, budget, &mut |subset| {
            reproduces(&with_body(&smaller, &original, &fields, subset))
        });
        smaller = with_body(&smaller, &original, &fields, &kept_fields);
    }
    failure.map_or(Ok(smaller), Err)
}

/// The capture with only the prefix operations in `kept` (indices into the
/// prefix) among the removable ones, and without the children of removed
/// operations.
fn with_prefix(capture: &Capture, removable: &[usize], kept: &[usize]) -> Capture {
    let removed = |index: &usize| removable.contains(index) && !kept.contains(index);
    let mut smaller = capture.clone();
    let numbered = capture.prefix.iter().enumerate();
    let prefix = numbered.filter(|(index, _)| !removed(index));
    smaller.prefix = prefix.map(|(_, operation)| operation.clone()).collect();
    let mut present: HashSet<&OperationId> = smaller.prefix.iter().map(|op| &op.id).collect();
    present.extend([&smaller.target.id, &smaller.startup.id]);
    let has_parent = |child: &Operation| child.parent.as_ref().is_some_and(|p| present.contains(p));
    smaller.children.retain(has_parent);
    smaller
}

fn with_body(capture: &Capture, original: &Value, fields: &[String], kept: &[String]) -> Capture {
    let mut removed = fields.to_vec();
    removed.retain(|field| !kept.contains(field));
    let mut smaller = capture.clone();
    if let Input::Http { body, .. } = &mut smaller.target.input {
        let value = without_fields(original, &removed);
        *body = Body::Json { value };
    }
    smaller
}
