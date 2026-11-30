//! Shrinks a capture before it is kept: delta debugging on the prefix
//! operations, then on the JSON fields of the target body. A step is kept
//! only when replay still gives the verdict the check must hold
//! (`still_fails` for a failure, `same` for a success), so a step that makes
//! replay diverge is rejected. The replay budget is
//! `MINIMIZER_REPLAYS`.

use std::collections::HashSet;

use reproit_engine::compare::compare;
use reproit_engine::minimize::{ddmin, removable_fields, removable_prefix, without_fields};
use reproit_record::limits::MINIMIZER_REPLAYS;
use reproit_record::{Body, Capture, Input, OperationId, Verdict};
use serde_json::Value;

use crate::app::{self, ReplayOptions};
use crate::config::Project;
use crate::error::CliError;

pub fn shrink(
    project: &Project,
    capture: &Capture,
    options: &ReplayOptions,
    holds: Verdict,
) -> Result<Capture, CliError> {
    let mut budget = MINIMIZER_REPLAYS;
    let mut failure: Option<CliError> = None;
    let mut reproduces = |candidate: &Capture| -> bool {
        match app::replay(project, candidate, options) {
            Ok(end) => compare(candidate, &end, &project.config.compare.ignore).verdict == holds,
            Err(error) => {
                failure.get_or_insert(error);
                false
            }
        }
    };
    let indices = removable_prefix(capture);
    let kept_indices = ddmin(&indices, &mut budget, &mut |subset| {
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
        let kept_fields = ddmin(&fields, &mut budget, &mut |subset| {
            reproduces(&with_body(&smaller, &original, &fields, subset))
        });
        smaller = with_body(&smaller, &original, &fields, &kept_fields);
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(smaller)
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
    smaller
        .children
        .retain(|child| child.parent.as_ref().is_some_and(|p| present.contains(p)));
    smaller
}

fn with_body(capture: &Capture, original: &Value, fields: &[String], kept: &[String]) -> Capture {
    let removed: Vec<String> = fields
        .iter()
        .filter(|f| !kept.contains(f))
        .cloned()
        .collect();
    let mut smaller = capture.clone();
    if let Input::Http { body, .. } = &mut smaller.target.input {
        let value = without_fields(original, &removed);
        *body = Body::Json { value };
    }
    smaller
}
