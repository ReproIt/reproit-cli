//! What an export tells the user: the kept values that are secrets, and, when the file does not
//! reproduce, the columns and fields that they can keep. No note holds a recorded value.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::scrubber::Scrubber;

/// The most names that one message lists.
const LISTED: usize = 12;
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
    pub warnings: BTreeSet<String>,
}

impl Notes {
    /// The values that replay read from the file, not from the warnings of the first pass.
    pub fn restart(&mut self) {
        self.replaced.clear();
        self.origins.clear();
    }

    /// What to keep so that the file can reproduce the failure. `evidence` is the report of the
    /// replay of the file, or its error.
    #[must_use]
    pub fn advice(&self, evidence: &str) -> Vec<String> {
        let mut lines = vec![
            "exported capture no longer reproduces the failure; use --keep-column or \
             --keep-value to preserve the minimal trigger"
                .to_owned(),
        ];
        let words = |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
        let seen = evidence.split(words).filter_map(|word| self.origins.get_key_value(word));
        let seen: BTreeSet<_> = seen.collect();
        for (synthetic, name) in seen.iter().take(LISTED) {
            lines.push(format!("{synthetic} stands for a value of `{name}`: --keep-column {name}"));
        }
        for (path, name) in self.differing(evidence) {
            lines.push(format!(
                "{path} of the recorded response holds a synthetic value: --keep-column {name}"
            ));
        }
        if !self.replaced.is_empty() {
            let listed: Vec<&str> = self.replaced.iter().take(LISTED).map(String::as_str).collect();
            let more = self.replaced.len() - listed.len();
            let more = if more > 0 { format!(" and {more} more") } else { String::new() };
            lines.push(format!(
                "export replaced values of: {}{more}. A replaced value can steer the app. Keep \
                 one with --keep-column NAME, or one value with --keep-value VALUE. A kept value \
                 is public",
                listed.join(", ")
            ));
        }
        lines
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
        named.take(LISTED).collect()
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
    pub(super) fn note_replaced(&mut self, name: &str, synthetic: &str) {
        if self.collecting || name.is_empty() || !self.is_name(name) {
            return;
        }
        self.notes.replaced.insert(name.to_owned());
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
}
