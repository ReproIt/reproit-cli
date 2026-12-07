//! Card numbers (decisions 177, 179, 187): 13 to 19 digits, in a string or
//! a JSON number, that pass the Luhn check, with no brand check. The digits
//! can have one kind of separator: one space or `-` with free groups, or
//! `.`, `/`, 2 or 3 spaces, or a tab with the groups of a card (`dotted`),
//! so dates, versions, and IP addresses do not match. A run is maximal and
//! does not match when an ASCII letter or `_` touches it (a hex digest).
//! In text, digits that are part of a decimal number (one `.` with digits
//! on both sides) or of an exponent form (`1.5e-17`) are no card (decisions
//! 219, 220), so a computed price or ratio stays raw.

use std::ops::{Range, RangeInclusive};

use super::{Found, Kind};

mod sub_run;

const CARD_DIGITS: RangeInclusive<usize> = 13..=19;
/// The typed JSON values that the SDKs write for a type that holds no card
/// (decision 249): a date or a time (`$date_ms` of the pg and mysql2 hooks,
/// MongoDB `$date` and `$timestamp`), bytes (`$bytes`, `$binary`), and an ID
/// (`$oid`, `$uuid`). Their digits are no card, and a mask would not decode.
const NO_CARD_TYPES: [&str; 7] = [
    "$date_ms",
    "$date",
    "$timestamp",
    "$bytes",
    "$binary",
    "$oid",
    "$uuid",
];
/// The longest JSON number text that the journal prefilter reads: 19
/// digits, a sign, a fraction, and an exponent fit.
const NUMBER_BYTES: usize = 40;
/// The longest run of spaces that is one separator.
const SPACES: usize = 3;

/// A separator byte, also of a tab as a JSON escape (`\t`).
fn is_separator(byte: u8) -> bool {
    matches!(byte, b' ' | b'.' | b'-' | b'/' | b'\t' | b'\\' | b't')
}

/// The kinds of separator, as bits, so a run can tell when it mixes them.
const ONE_SPACE: u8 = 1;
const DASH: u8 = 2;
const DOT: u8 = 4;
const SLASH: u8 = 8;
const SPACES_KIND: u8 = 16;
const TAB: u8 = 32;
/// The kinds after which the groups must have the shape of a card.
const SHAPED: u8 = DOT | SLASH | SPACES_KIND | TAB;

/// The separator at `at`, after a digit: its kind and its length in bytes,
/// when a digit comes after it.
fn separator(bytes: &[u8], at: usize) -> Option<(u8, usize)> {
    let (kind, len) = match *bytes.get(at)? {
        b' ' => {
            let rest = bytes.get(at..).unwrap_or_default().iter().take(SPACES + 1);
            let len = rest.take_while(|b| **b == b' ').count();
            match len {
                1 => (ONE_SPACE, 1),
                2..=SPACES => (SPACES_KIND, len),
                _ => return None,
            }
        }
        b'-' => (DASH, 1),
        b'.' => (DOT, 1),
        b'/' => (SLASH, 1),
        b'\t' => (TAB, 1),
        // A tab as a JSON escape, with one more `\\` in each level of JSON
        // text in a string, so the prefilter takes what `find` takes.
        b'\\' => {
            let rest = bytes.get(at..).unwrap_or_default();
            let len = rest.iter().take_while(|b| **b == b'\\').count();
            (bytes.get(at + len) == Some(&b't')).then_some((TAB, len + 1))?
        }
        _ => return None,
    };
    let digit = bytes.get(at + len).is_some_and(u8::is_ascii_digit);
    digit.then_some((kind, len))
}

fn is_word(byte: Option<&u8>) -> bool {
    byte.is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
}

/// True when the digits at `start` are the exponent of a number with a
/// sign (`1.5e-17`). Without a sign the `e` is a word byte.
pub(super) fn is_exponent(bytes: &[u8], start: usize) -> bool {
    let byte = |back: usize| start.checked_sub(back).map(|at| bytes[at]);
    matches!(byte(1), Some(b'+' | b'-'))
        && matches!(byte(2), Some(b'e' | b'E'))
        && byte(3).is_some_and(|b| b.is_ascii_digit() || b == b'.')
}

struct Run {
    end: usize,
    len: usize,
    /// The Luhn sum of the digits so far, with the last one as it is (the
    /// check digit) and with it doubled. Each new digit swaps the roles.
    sums: (u32, u32),
    kinds: u8,
    /// The digits of the first groups. A card has at most 5 groups.
    groups: [u8; GROUPS],
    count: usize,
}

const GROUPS: usize = 6;

/// A digit doubled by the Luhn check, with 9 taken off above 9.
const DOUBLED: [u32; 10] = [0, 2, 4, 6, 8, 1, 3, 5, 7, 9];

impl Run {
    /// The run that starts at the digit at `start`. Callers go on after its
    /// end, so a long run costs linear work once.
    fn at(bytes: &[u8], start: usize) -> Run {
        let mut run = Run {
            end: start,
            len: 0,
            sums: (0, 0),
            kinds: 0,
            groups: [0; GROUPS],
            count: 0,
        };
        loop {
            let first = run.len;
            while let Some(&byte) = bytes.get(run.end).filter(|b| b.is_ascii_digit()) {
                let digit = byte - b'0';
                let (last, doubled) = run.sums;
                run.sums = (
                    doubled + u32::from(digit),
                    last + DOUBLED[usize::from(digit)],
                );
                run.len += 1;
                run.end += 1;
            }
            if let Some(group) = run.groups.get_mut(run.count) {
                *group = u8::try_from(run.len - first).unwrap_or(u8::MAX);
            }
            run.count += 1;
            let Some((kind, len)) = separator(bytes, run.end) else {
                return run;
            };
            run.kinds |= kind;
            run.end += len;
        }
    }

    fn card(&self) -> bool {
        let digits = CARD_DIGITS.contains(&self.len) && self.sums.0.is_multiple_of(10);
        let shaped = || {
            self.kinds & SHAPED == 0 || (self.count <= GROUPS && dotted(&self.groups[..self.count]))
        };
        // Two groups and one `.` are a decimal number, which `dotted`
        // already refuses.
        digits && self.kinds.count_ones() <= 1 && shaped()
    }
}

/// The groups of a card: groups of 4 with a last group of 1 to 4 digits, or
/// the American Express and Diners Club forms 4-6-5 and 4-6-4.
fn dotted(groups: &[u8]) -> bool {
    let Some((last, init)) = groups.split_last() else {
        return false;
    };
    let fours = init.len() >= 3 && init.iter().all(|&g| g == 4) && (1..=4).contains(last);
    fours || matches!(groups, [4, 6, 4 | 5])
}

/// Calls `each` with each card in `text` until it returns false.
pub(super) fn find(bytes: &[u8], each: &mut dyn FnMut(Found) -> bool) {
    let mut at = 0;
    while let Some(skip) = bytes[at..].iter().position(u8::is_ascii_digit) {
        // Each digit after the end of a run starts a run.
        let start = at + skip;
        let run = Run::at(bytes, start);
        let alone = !is_word(start.checked_sub(1).map(|i| &bytes[i]))
            && !is_word(bytes.get(run.end))
            && !is_exponent(bytes, start);
        let mut emit = |span: Range<usize>| {
            each(Found {
                span,
                kind: Kind::Card,
            })
        };
        let more = if run.card() && alone {
            emit(start..run.end)
        } else {
            sub_run::find(bytes, start, &run, &mut emit)
        };
        if !more {
            return;
        }
        at = run.end;
    }
}

/// True when raw JSON bytes can hold a card that `find` finds in a string,
/// or a JSON number that `card_number` finds. A false hit costs a parse.
/// The loop reads every fourth byte: each 4 bytes of a card or a number hold
/// a digit, or a separator, `.`, `e`, or a sign with a digit within two
/// bytes after it. In a card with 2 or 3 spaces or an escaped tab, each
/// group of 4 digits holds such a byte.
pub(super) fn has_card(bytes: &[u8]) -> bool {
    let run_byte = |b: u8| b.is_ascii_digit() || is_separator(b);
    let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    let mut at = 0;
    while at < bytes.len() {
        let digit = match NEAR[usize::from(bytes[at])] {
            1 => at,
            2 if digit(at + 1) => at + 1,
            2 if matches!(bytes.get(at + 1), Some(b'+' | b'-')) && digit(at + 2) => at + 2,
            _ => {
                at += 4;
                continue;
            }
        };
        let mut start = digit;
        while start > 0 && run_byte(bytes[start - 1]) {
            start -= 1;
        }
        let end = digit + bytes[digit..].iter().take_while(|b| run_byte(**b)).count();
        // Most runs (IDs, dates, prices) are shorter than a card: only the
        // bytes around them are read, for an exponent.
        if end - start >= *CARD_DIGITS.start() {
            if long_card(bytes, start, end) {
                return true;
            }
        } else if near_exponent(bytes, start, end) && number_card(bytes, digit) {
            return true;
        }
        // The next card or number starts after `end` and spans 4 bytes or
        // more, so it holds `end + 4` or a later byte that the loop reads.
        at = end + 4;
    }
    false
}

/// True when a run in the digits and separators from `start` to `end`
/// holds a card, or is part of a JSON number that is one.
fn long_card(bytes: &[u8], start: usize, end: usize) -> bool {
    let mut at = start;
    while let Some(skip) = bytes[at..end].iter().position(u8::is_ascii_digit) {
        let first = at + skip;
        let run = Run::at(bytes, first);
        // A number with a fraction can be a card when 13 digits stand
        // before its `.`.
        let dotted = run.kinds & DOT != 0 && run.len > *CARD_DIGITS.start();
        let number = dotted || near_exponent(bytes, first, run.end);
        if raw_card(bytes, first, &run) || (number && number_card(bytes, first)) {
            return true;
        }
        at = run.end;
    }
    false
}

/// 1 for a digit, 2 for a byte that a digit can come after in a card or a
/// JSON number.
const NEAR: [u8; 256] = {
    let mut table = [0; 256];
    let mut byte = b'0';
    while byte <= b'9' {
        table[byte as usize] = 1;
        byte += 1;
    }
    let mut index = 0;
    let next = b" .-/+eE";
    while index < next.len() {
        table[next[index] as usize] = 2;
        index += 1;
    }
    table
};

/// The card test of `find` on raw JSON, a superset of it: the byte before
/// the run is not read, because a JSON escape can end there, and a decimal
/// number or an exponent is not refused. The hex digits of a `\u`
/// escape can join the run, so the run after the escape is read too.
fn raw_card(bytes: &[u8], start: usize, run: &Run) -> bool {
    let alone = |run: &Run| !is_word(bytes.get(run.end));
    if (run.card() && alone(run)) || sub_run::any(bytes, start, run) {
        return true;
    }
    let Some(mut after) = escape_end(bytes, start) else {
        return false;
    };
    if let Some((_, len)) = separator(bytes, after) {
        after += len;
    }
    let digit = bytes.get(after).is_some_and(u8::is_ascii_digit);
    digit && after < run.end && {
        let rest = Run::at(bytes, after);
        (rest.card() && alone(&rest)) || sub_run::any(bytes, after, &rest)
    }
}

/// Where a `\u` escape ends that starts at most 5 bytes before `start` and
/// ends after it.
fn escape_end(bytes: &[u8], start: usize) -> Option<usize> {
    let hex = |range: Range<usize>| bytes[range].iter().all(u8::is_ascii_hexdigit);
    (start.saturating_sub(5)..start.saturating_sub(1))
        .find(|&p| bytes[p] == b'\\' && bytes[p + 1] == b'u' && hex(p + 2..start))
        .map(|p| p + 6)
        .filter(|&end| end <= bytes.len())
}

/// True when an `e` of a JSON number exponent stands after the run, or
/// before it with or without a sign.
fn near_exponent(bytes: &[u8], start: usize, end: usize) -> bool {
    let exponent = |at: usize| bytes.get(at).is_some_and(|b| b | 0x20 == b'e');
    exponent(end) || exponent(start.wrapping_sub(1)) || exponent(start.wrapping_sub(2))
}

/// True when the JSON number text around `at` is a card, or is too long to
/// be read here.
fn number_card(bytes: &[u8], at: usize) -> bool {
    let number_byte = |b: u8| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-');
    let mut start = at;
    while start > 0 && number_byte(bytes[start - 1]) {
        if at - start >= NUMBER_BYTES {
            return true;
        }
        start -= 1;
    }
    let run = bytes[start..].iter().take(NUMBER_BYTES + 1);
    let len = run.take_while(|b| number_byte(**b)).count();
    if len > NUMBER_BYTES {
        return true;
    }
    let text = std::str::from_utf8(&bytes[start..start + len]).unwrap_or_default();
    let number = text.parse::<serde_json::Number>().ok();
    number.and_then(|number| card_number(&number)).is_some()
}

/// True when `value` is a typed value of a type that holds no card: an
/// object with one key of `NO_CARD_TYPES`. A number wrapper (`$bigint`,
/// `$numberLong`, `$numberDecimal`) can hold a card, so the card rule reads it.
pub fn holds_no_card(value: &serde_json::Value) -> bool {
    let typed = |map: &serde_json::Map<String, serde_json::Value>| {
        map.len() == 1 && map.keys().all(|key| NO_CARD_TYPES.contains(&key.as_str()))
    };
    value.as_object().is_some_and(typed)
}

/// The digits of a JSON number that is a card, which redaction masks and
/// `keep` refuses: not negative, and a whole number with the card digits.
/// An f64 above 2^53 can have other digits than the sender wrote.
pub fn card_number(number: &serde_json::Number) -> Option<String> {
    let text = match number.as_u64() {
        Some(value) if !(1_000_000_000_000..10_000_000_000_000_000_000).contains(&value) => {
            return None;
        }
        Some(value) => value.to_string(),
        None => {
            let value = number.as_f64()?;
            let whole = value.fract() == 0.0 && (1e12..1e19).contains(&value);
            whole.then(|| format!("{value:.0}"))?
        }
    };
    let run = Run::at(text.as_bytes(), 0);
    (run.end == text.len() && run.card()).then_some(text)
}

#[cfg(test)]
mod tests;
