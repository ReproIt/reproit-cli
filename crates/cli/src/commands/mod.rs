//! One file per command. `keep` uses `minimize`, `port`, `fresh`, and
//! `review`. `init` uses `coverage`, `file_reads`, `python`, and `rust_edits`.

use crate::stdout::outln;
use std::process::ExitCode;

pub mod bugs;
pub mod check;
pub mod coverage;
pub mod file_reads;
pub mod fresh;
pub mod init;
pub mod keep;
pub mod mcp;
pub mod minimize;
pub mod port;
pub mod python;
pub mod remove;
pub mod replay;
pub mod retention;
pub mod review;
pub mod rust_edits;

/// Prints `value` as JSON with `--json`, else `text`. Scripts read the JSON,
/// and `mcp` returns the same values. Gives the exit code of a success.
pub fn print<T: serde::Serialize>(json: bool, value: &T, text: impl FnOnce(&T)) -> ExitCode {
    if json {
        let pretty = serde_json::to_string_pretty(value).unwrap_or_default();
        outln!("{pretty}");
    } else {
        text(value);
    }
    ExitCode::SUCCESS
}

/// Output text with its personal data masked: the guard after redaction at the
/// source (decision 241). Bare digits stay: a millisecond time can pass the card
/// check. A card in a value is quoted, and stays masked.
pub fn masked(text: &str) -> String {
    use reproit_engine::redact::pii;
    let mut out = text.to_owned();
    for found in pii::find(text).iter().rev() {
        let raw = &text[found.span.clone()];
        let bare =
            !text[..found.span.start].ends_with('"') && raw.bytes().all(|b| b.is_ascii_digit());
        if !(found.kind == pii::Kind::Card && bare) {
            let mask = reproit_engine::buffer::rules_redactor().masked_text(raw);
            out.replace_range(found.span.clone(), &mask);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// Decision 241: a time that passes the card check stays, in a detail and
    /// in a capture ID, and an email and a quoted card are masked.
    #[test]
    fn output_masks_personal_data_and_keeps_times() {
        let text = "s-1796315793721-1a: $.at: 1 became 1796315793721, \
                    [\"4111111111111111\"] capture.20@example.invalid";
        let out = super::masked(text);
        assert!(out.starts_with("s-1796315793721-1a: $.at: 1 became 1796315793721, "));
        assert!(
            !out.contains("4111111111111111") && !out.contains("capture.20"),
            "{out}"
        );
        assert_eq!(out.matches("redacted-").count(), 2, "{out}");
    }
}
