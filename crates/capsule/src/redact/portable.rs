//! The placeholders of an exported capture. `reproit export` writes them, and the matcher reads
//! them back, because an app sends its own constants where the exported call holds a placeholder.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

/// Each form has fixed parts that a real value almost never has.
const FORMS: &str = concat!(
    r"(?i)\bstr_[0-9]{3,}|\buser_[0-9]+(?:@|%40)example\.invalid|\bhost-[0-9]+\.example\.invalid",
    r"|\btok_[0-9a-f]{16}|\b00000000-0000-[0-9a-f]000-8000-[0-9a-f]{12}|\b0{8}[0-9a-f]{8,}\b",
    r"|\b(?:192\.0\.2|198\.51\.100|203\.0\.113)\.[0-9]{1,3}\b|\b2001:db8::[0-9a-f]{1,4}\b",
    r"|(?:\+|%2B|\b)(?:1|3|93)0{3,}(?:[0-9]{2}[1-9]|[0-9][1-9]0|[1-9]00)\b"
);

/// Where the placeholders of an exported capture are in `text`, in order.
#[must_use]
pub fn placeholder_ranges(text: &str) -> Vec<Range<usize>> {
    static BUILT: LazyLock<Regex> = LazyLock::new(|| Regex::new(FORMS).expect("fixed pattern"));
    BUILT.find_iter(text).map(|found| found.range()).collect()
}
