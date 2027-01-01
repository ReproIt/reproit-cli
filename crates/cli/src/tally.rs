//! The results of one `reproit check` run: one [`Checked`] per check, and the text lines, JSON,
//! and exit code that they give. `markdown.rs` reads the same values.

use serde_json::{Value, json};

use crate::behavior::Behavior;
use crate::output;
use crate::replay::{Report, Verdict};
use crate::trace::TraceRun;

/// What one check gave. `Err` holds the message of a check that could not run.
pub enum Replayed {
    Capture(Result<Box<Report>, String>),
    Trace(Result<TraceRun, String>),
}

/// One check of the run.
pub struct Checked {
    /// `[bug] name (id)`, `trace name (t-...)`, or the ID of a capture that did not load.
    pub label: String,
    pub replayed: Replayed,
}

impl Checked {
    /// `None` for a check that could not run.
    #[must_use]
    pub fn verdict(&self) -> Option<Verdict> {
        match &self.replayed {
            Replayed::Capture(Ok(report)) => Some(report.result),
            Replayed::Trace(Ok(run)) => Some(run.verdict),
            Replayed::Capture(Err(_)) | Replayed::Trace(Err(_)) => None,
        }
    }

    #[must_use]
    pub fn passed(&self) -> bool {
        matches!(self.verdict(), Some(Verdict::Fixed | Verdict::NotCalled | Verdict::Pass))
    }

    #[must_use]
    pub fn upstream_sockets(&self) -> u64 {
        match &self.replayed {
            Replayed::Capture(Ok(report)) => report.upstream_sockets,
            Replayed::Trace(Ok(run)) => run.upstream_sockets,
            Replayed::Capture(Err(_)) | Replayed::Trace(Err(_)) => 0,
        }
    }

    /// See [`output::transaction_notes`].
    #[must_use]
    pub fn transaction_notes(&self) -> String {
        match &self.replayed {
            Replayed::Capture(Ok(report)) => output::transaction_notes(report),
            Replayed::Trace(Ok(run)) => run.transaction_notes.clone(),
            Replayed::Capture(Err(_)) | Replayed::Trace(Err(_)) => String::new(),
        }
    }

    /// The entry of `checks` in `reproit check --json`.
    #[must_use]
    pub fn json(&self) -> Value {
        match &self.replayed {
            Replayed::Capture(Ok(report)) => serde_json::to_value(report).unwrap_or(Value::Null),
            Replayed::Trace(Ok(run)) => run.json.clone(),
            Replayed::Capture(Err(message)) | Replayed::Trace(Err(message)) => {
                json!({"id": self.label, "result": "error", "message": message})
            }
        }
    }

    /// The text lines: `PASS`, `REGRESSION` with the behavior diff, `ERROR`, or the full text of
    /// a divergence.
    fn lines(&self) -> Vec<String> {
        let label = &self.label;
        let diverged = self.verdict() == Some(Verdict::Diverged);
        match &self.replayed {
            Replayed::Capture(Err(message)) | Replayed::Trace(Err(message)) => {
                vec![format!("ERROR {label}: {message}")]
            }
            Replayed::Capture(Ok(report)) if self.passed() && report.warning.is_some() => {
                let warning = output::warning_line(report) + &output::side_notes(report);
                vec![format!("PASS {label}: {}{warning}", output::verdict_text(report))]
            }
            Replayed::Capture(Ok(report)) if self.passed() => {
                let note = report.note.map_or(String::new(), |note| format!(": {note}"));
                vec![format!("PASS {label}{note}{}", output::side_notes(report))]
            }
            _ if self.passed() => vec![format!("PASS {label}{}", self.transaction_notes())],
            Replayed::Capture(Ok(report)) if diverged => vec![output::report_text(report)],
            Replayed::Trace(Ok(run)) if diverged => vec![run.text()],
            Replayed::Capture(Ok(report)) => {
                let summary = output::outcome_summary(report.status, report.error.as_ref());
                let items = report.behavior.iter().flat_map(Behavior::items);
                let items = items.map(|item| format!("  {item}"));
                let warning = output::warning_line(report) + &output::side_notes(report);
                let first = format!("REGRESSION {label}: {summary}{warning}");
                std::iter::once(first).chain(items).collect()
            }
            Replayed::Trace(Ok(run)) => vec![format!("REGRESSION {label}: {}", run.summary)],
        }
    }
}

/// How many checks passed, failed, diverged, or could not run.
#[derive(Debug, Default)]
pub struct Tally {
    pub pass: usize,
    pub fails: usize,
    pub diverged: usize,
    pub errors: usize,
}

impl Tally {
    #[must_use]
    pub fn of(checked: &[Checked]) -> Self {
        let mut tally = Self::default();
        for check in checked {
            match check.verdict() {
                Some(Verdict::Fixed | Verdict::NotCalled | Verdict::Pass) => tally.pass += 1,
                Some(Verdict::StillFails | Verdict::Regression) => tally.fails += 1,
                Some(Verdict::Diverged) => tally.diverged += 1,
                None => tally.errors += 1,
            }
        }
        tally
    }

    /// The result name and the exit code: a regression wins over a divergence, which wins over
    /// an error.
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

/// The number of passing success checks, whose pass only means that nothing changed.
#[must_use]
pub fn unchanged(checked: &[Checked]) -> usize {
    checked.iter().filter(|c| c.verdict() == Some(Verdict::Pass)).count()
}

/// The text of the run, one or more lines per check.
#[must_use]
pub fn lines(checked: &[Checked]) -> Vec<String> {
    checked.iter().flat_map(Checked::lines).collect()
}
