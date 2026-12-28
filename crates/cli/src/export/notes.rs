//! What an export tells the user: the kept values that are secrets, and, when the file does not
//! reproduce, the columns and fields that they can keep. No note holds a recorded value.

use std::collections::{BTreeMap, BTreeSet};

use reproit_record::{Call, Capture};
use serde_json::Value;

use super::scrubber::Scrubber;

/// The most names that the text lists. The JSON output has all of them.
const LISTED: usize = 200;
/// The most names that are tried, to tell whether export would take them.
const TRIED: usize = 100;
/// The first parts of password hashes.
const HASHES: [&str; 13] = [
    "pbkdf2", "$2a$", "$2b$", "$2y$", "$argon2", "$scrypt$", "scrypt$", "$1$", "$5$", "$6$",
    "sha1$", "md5$", "{SSHA}",
];
/// The starts of the synthetic values that say which value they stand for.
const SYNTHETIC: [&str; 4] = ["str_", "tok_", "user_", "host-"];

#[derive(Clone, Debug, Default)]
pub struct Notes {
    /// The columns and fields with a value that the export replaced.
    replaced: BTreeSet<String>,
    /// A synthetic value and the column or field that it stands in.
    origins: BTreeMap<String, String>,
    /// A replaced value, in lower case, and the column or field that it stands in.
    places: BTreeMap<String, String>,
    pub warnings: BTreeSet<String>,
}

impl Notes {
    /// The values that replay read from the file, not from the warnings of the first pass.
    pub fn restart(&mut self) {
        self.replaced.clear();
        self.origins.clear();
        self.places.clear();
    }

    /// All columns and fields with a replaced value.
    #[must_use]
    pub fn replaced(&self) -> Vec<&str> {
        self.replaced.iter().map(String::as_str).collect()
    }

    /// The columns and fields that hold one of `values`.
    #[must_use]
    pub fn places<'a>(&self, values: impl Iterator<Item = &'a String>) -> Vec<String> {
        let found = values.filter_map(|value| self.places.get(&value.to_lowercase()));
        found.collect::<BTreeSet<_>>().into_iter().cloned().collect()
    }

    /// What to keep so that the file can reproduce the failure. `evidence` is the report of the
    /// replay of the file, or its error. `takes` says whether export still writes a file when
    /// the name is kept too.
    #[must_use]
    pub fn advice(
        &self,
        evidence: &str,
        clues: &Clues,
        mut takes: impl FnMut(&str) -> bool,
    ) -> Advice {
        let mut tried: BTreeMap<&str, bool> = BTreeMap::new();
        let mut kept = |name: &str, tried: &mut BTreeMap<_, _>| {
            let name = self.replaced.get(name)?;
            let room = tried.len() < TRIED;
            Some(*tried.entry(name.as_str()).or_insert_with(|| !room || takes(name)))
        };
        let mut advice = Advice::default();
        advice.lines.push(
            "exported capture no longer reproduces the failure; use --keep-column or \
             --keep-value to preserve the minimal trigger"
                .to_owned(),
        );
        for (why, name) in self.pointed(evidence, clues) {
            if kept(&name, &mut tried) == Some(true) && !advice.suggested.contains(&name) {
                advice.lines.push(format!("{why}: --keep-column {name}"));
                advice.suggested.push(name);
            }
        }
        for name in &self.replaced {
            kept(name, &mut tried);
        }
        let refused = |name: &str| tried.get(name) == Some(&false);
        advice.cannot_keep = self.replaced.iter().filter(|name| refused(name)).cloned().collect();
        let free: Vec<&str> =
            self.replaced.iter().map(String::as_str).filter(|name| !refused(name)).collect();
        if !free.is_empty() {
            let listed = free.iter().take(LISTED).copied().collect::<Vec<_>>().join(", ");
            let more = free.len().saturating_sub(LISTED);
            let more =
                if more > 0 { format!(" and {more} more (see --json)") } else { String::new() };
            advice.lines.push(format!(
                "export replaced values of: {listed}{more}. A replaced value can steer the app. \
                 Keep one with --keep-column NAME, or one value with --keep-value VALUE. A kept \
                 value is public"
            ));
        }
        if !advice.cannot_keep.is_empty() {
            advice.lines.push(format!(
                "export also replaced these, which cannot be kept because the file would then hold \
                 a private value: {}",
                advice.cannot_keep.join(", ")
            ));
        }
        advice
    }

    /// The names that the replay points to, the strongest first, each with the reason: a field
    /// of the response that differs, then a value of the report or of the request that the SQL
    /// holds too, which is most often a constant that the app compares. Without either, each
    /// value that the report names.
    fn pointed(&self, evidence: &str, clues: &Clues) -> Vec<(String, String)> {
        let mut found: Vec<(String, String)> = self
            .differing(evidence)
            .into_iter()
            .map(|(path, name)| {
                (format!("{path} of the recorded response holds a synthetic value"), name)
            })
            .collect();
        let words = |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        let synthetics = |text: &str| -> BTreeSet<(&String, &String)> {
            text.split(words).filter_map(|word| self.origins.get_key_value(word)).collect()
        };
        let reported = synthetics(evidence);
        let in_sql: BTreeSet<&str> = clues.sql.split(words).collect();
        let mut constants = reported.clone();
        constants.extend(synthetics(&clues.request));
        constants.retain(|(synthetic, _)| in_sql.contains(synthetic.as_str()));
        found.extend(constants.into_iter().map(|(synthetic, name)| {
            let why = format!("{synthetic} stands for a value of `{name}` that the SQL holds too");
            (why, name.clone())
        }));
        if found.is_empty() {
            found.extend(reported.into_iter().map(|(synthetic, name)| {
                (format!("{synthetic} stands for a value of `{name}`"), name.clone())
            }));
        }
        found
    }

    /// The paths of the behavior diff that end in a replaced name.
    fn differing(&self, evidence: &str) -> Vec<(String, String)> {
        let report: Value = serde_json::from_str(evidence).unwrap_or_default();
        let fields = report["behavior"]["fields"].as_array().into_iter().flatten();
        let paths = fields.filter_map(|field| field["path"].as_str());
        let named = paths.filter_map(|path| {
            let last = path.rsplit('.').next()?.split('[').next()?;
            self.replaced.contains(last).then(|| (path.to_owned(), last.to_owned()))
        });
        named.collect()
    }
}

/// What a failed verification tells the user.
#[derive(Debug, Default)]
pub struct Advice {
    pub lines: Vec<String>,
    /// The names that the replay points to.
    pub suggested: Vec<String>,
    /// The replaced names that export refuses to keep.
    pub cannot_keep: Vec<String>,
}

/// The refusal of a file that would hold a private value. It names places, never a value.
#[derive(Debug)]
pub struct PrivateLeft {
    pub places: Vec<String>,
}

impl std::fmt::Display for PrivateLeft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a private value is still in the export, so no file was written")?;
        if self.places.is_empty() {
            return Ok(());
        }
        let places: Vec<String> = self.places.iter().map(|p| format!("`{p}`")).collect();
        write!(f, ". It is a value of the column or field {}", places.join(", "))
    }
}

impl std::error::Error for PrivateLeft {}

/// What the code of the app shows about an exported file, to order the advice.
#[derive(Debug, Default)]
pub struct Clues {
    /// The SQL of all calls.
    pub sql: String,
    /// The request, as JSON text.
    pub request: String,
}

impl Clues {
    #[must_use]
    pub fn of(capture: &Capture) -> Self {
        let effects = capture.effects.iter().chain(&capture.boot).chain(&capture.support);
        let mut sql = Vec::new();
        for effect in effects {
            match &effect.call {
                Call::Postgres { steps } => sql.extend(steps.iter().map(|step| step.sql.as_str())),
                Call::Mysql { sql: text, .. } | Call::Mssql { sql: text, .. } => sql.push(text),
                _ => {}
            }
        }
        let request = serde_json::to_string(&capture.request).unwrap_or_default();
        Self { sql: sql.join("\n"), request }
    }
}

/// True for a password hash, a private key, or a text that the redaction patterns mask.
fn is_secret_shaped(scrubber: &Scrubber, value: &str) -> bool {
    let mut masked = value.to_owned();
    scrubber.redactor.text(&mut masked);
    masked != value
        || HASHES.iter().any(|start| value.starts_with(start))
        || value.contains("PRIVATE KEY")
}

impl Scrubber {
    pub(super) fn note_replaced(&mut self, name: &str, value: &str, synthetic: &str) {
        if self.collecting || name.is_empty() || !self.is_name(name) {
            return;
        }
        self.notes.replaced.insert(name.to_owned());
        self.notes.places.insert(value.to_lowercase(), name.to_owned());
        if SYNTHETIC.iter().any(|start| synthetic.starts_with(start)) {
            self.notes.origins.insert(synthetic.to_owned(), name.to_owned());
        }
    }

    pub(super) fn note_kept(&mut self, name: &str, value: &str) {
        let private = !name.is_empty() && self.is_private(name);
        if value.is_empty() || !(private || is_secret_shaped(self, value)) {
            return;
        }
        let what = if name.is_empty() || !self.is_name(name) {
            "a value".to_owned()
        } else {
            format!("a value of `{name}`")
        };
        self.notes.warnings.insert(format!(
            "the export keeps {what} that can be a password hash, a key, or other private data. \
             Anyone with the file can read it"
        ));
    }

    /// The name of a recorded value. Replay looks a value up by the name that the live app gives,
    /// so a name stays, and only the data inside it changes as that data changes elsewhere.
    pub(super) fn value_name(&mut self, name: &str) -> String {
        if self.is_kept(name) {
            self.note_kept("", name);
            return name.to_owned();
        }
        let delimiter = |c: char| matches!(c, ':' | '/' | '|' | '=' | '#' | '?' | ',' | ' ');
        let email = |part: &str| part.contains('@') && part.contains('.');
        let secret = is_secret_shaped(self, name)
            || self.recorded(name) != name
            || name.split(delimiter).any(email);
        let data = !name.contains(delimiter) && self.is_data(name);
        let new = if secret || data {
            self.opaque(name)
        } else {
            let mut new = String::new();
            for (at, piece) in name.split_inclusive(delimiter).enumerate() {
                let part = piece.trim_end_matches(delimiter);
                if is_identifier(part) || at > 0 && self.is_data(part) {
                    new += &self.text("", part);
                } else {
                    new += part;
                }
                new += &piece[part.len()..];
            }
            new
        };
        if new != name {
            self.notes.warnings.insert(format!(
                "the name of a recorded value holds a secret or data, so the file has `{new}`. \
                 Replay finds it only when the app builds that name from the values of the file. \
                 --keep-value NAME keeps it"
            ));
        }
        new
    }
}

/// An ID: a UUID, a long hex text, or a run of 7 digits or more.
fn is_identifier(part: &str) -> bool {
    let hex = part.len() >= 16 && part.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    let digits = part.split(|c: char| !c.is_ascii_digit()).any(|run| run.len() >= 7);
    hex || digits
}
