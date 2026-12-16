//! The verdicts of one `reproit check` run, as the lines and the exit code it prints.

use anyhow::Result;
use serde_json::{Value, json};

use crate::behavior::Behavior;
use crate::replay::Verdict;

fn behavior_lines(json: &Value) -> Vec<String> {
    let behavior = json.get("behavior").cloned().and_then(|b| serde_json::from_value(b).ok());
    behavior
        .map_or_else(Vec::new, |b: Behavior| b.items().iter().map(|i| format!("  {i}")).collect())
}

#[derive(Default)]
pub struct Tally {
    pub fails: u32,
    pub diverged: u32,
    pub errors: u32,
}

impl Tally {
    /// Notes one replayed check (verdict, JSON, outcome summary, full text). True if it passed.
    pub fn add(
        &mut self,
        name: &str,
        replayed: Result<(Verdict, Value, String, String)>,
        lines: &mut Vec<String>,
        results: &mut Vec<Value>,
    ) -> bool {
        let (verdict, json, summary, text) = match replayed {
            Ok(replayed) => replayed,
            Err(err) => {
                self.errors += 1;
                lines.push(format!("ERROR {name}: {err:#}"));
                results.push(json!({"id": name, "result": "error", "message": format!("{err:#}")}));
                return false;
            }
        };
        let extra = behavior_lines(&json);
        results.push(json);
        match verdict {
            Verdict::Fixed | Verdict::NotCalled | Verdict::Pass => {
                lines.push(format!("PASS {name}"));
                return true;
            }
            Verdict::StillFails | Verdict::Regression => {
                self.fails += 1;
                let detail =
                    if summary.is_empty() { String::new() } else { format!(": {summary}") };
                lines.push(format!("REGRESSION {name}{detail}"));
                lines.extend(extra);
            }
            Verdict::Diverged => {
                self.diverged += 1;
                lines.push(text);
            }
        }
        false
    }

    #[must_use]
    pub fn result(&self) -> (&'static str, i32) {
        match (self.fails, self.diverged, self.errors) {
            (0, 0, 0) => ("pass", 0),
            (1.., _, _) => ("regression", 1),
            (0, 1.., _) => ("diverged", 3),
            (0, 0, 1..) => ("error", 2),
        }
    }
}
