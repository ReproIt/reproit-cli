//! Pattern masking of personal data in text that no field rule names:
//! emails, phone numbers, US social security numbers, and payment card
//! numbers. Trial 9 found them in clear in free text (`"gift_message"`) and
//! in URL-encoded queries, and trial 10 found a card number in clear.
//!
//! The detector is one pass over bytes with no backtracking beyond a few
//! bytes. Each match must stand alone: the byte before it is not ASCII
//! alphanumeric and not `-`, `_`, `.`, or `/`, and the byte after it is not
//! alphanumeric, `-`, or `_`, and not `.` before a digit. So IDs, versions,
//! dates, and IP addresses do not match. A bare run of digits never matches,
//! because IDs and timestamps have that shape, except a card number: 13 to
//! 19 digits with a card brand prefix and a valid Luhn check digit, bare or
//! in groups with one separator (a space, `-`, or `.`). A timestamp starts
//! with `1`, which no brand has. A card can also be a JSON number
//! (`card_number`). An email is the exception at the start: its local part
//! takes all the bytes it can, so it also matches after `/`
//! (`/users/carol@corp.io`).

use std::ops::Range;

use reproit_record::limits::BODY_BYTES;

mod redactor;

/// Longer texts are not scanned, so a hostile body cannot cost unbounded
/// work. No captured string is longer: a larger body keeps only its digest.
const TEXT_BYTES: usize = BODY_BYTES;
/// `has_any` reads a whole journal record, which can hold a body and more.
/// A longer record is always parsed, and the parse scans each string.
const RECORD_BYTES: usize = 4 * BODY_BYTES;
/// A text with more matches keeps the rest. Masks replace values
/// everywhere, so a value found once is masked in all its places.
const MATCHES_PER_TEXT: usize = 256;
const LOCAL_BYTES: usize = 64;
const DOMAIN_BYTES: usize = 253;
/// The last label of a file name, which `icon@2x.png` has.
const FILE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "js", "mjs", "css", "map", "json", "html",
];
/// The domain of an email mask. `.invalid` is reserved, so no person has it.
const MASK_DOMAIN: &str = "redacted.invalid";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Email,
    /// An email with `%40` for `@`, as in a URL query.
    EncodedEmail,
    Phone,
    Ssn,
    /// A payment card number (PAN). PCI DSS forbids it in clear.
    Card,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Byte range in the text.
    pub span: Range<usize>,
    pub kind: Kind,
}

/// The personal data in `text`, in order, at most `MATCHES_PER_TEXT`.
pub fn find(text: &str) -> Vec<Found> {
    find_bytes(text.as_bytes())
}

/// The matches are ASCII, so each span of valid UTF-8 is on char boundaries.
fn find_bytes(bytes: &[u8]) -> Vec<Found> {
    let mut found = Vec::new();
    if bytes.len() <= TEXT_BYTES {
        scan(bytes, Mode::Strict, &mut |hit| {
            found.push(hit);
            found.len() < MATCHES_PER_TEXT
        });
    }
    found
}

/// True when a journal record (JSON bytes) can hold personal data. It finds
/// all that `find` finds in the strings of the record, also after a JSON
/// escape such as `\n` before a match, and in URL-encoded form (`%2B1+212`).
/// A false hit only costs a parse.
pub fn has_any(bytes: &[u8]) -> bool {
    if bytes.len() > RECORD_BYTES {
        return true;
    }
    let mut any = false;
    scan(bytes, Mode::Loose, &mut |_| {
        any = true;
        false
    });
    if !any && url_coded(bytes) {
        scan(&url_decode(bytes, 0).0, Mode::Loose, &mut |_| {
            any = true;
            false
        });
    }
    any
}

/// The text of a phone number or SSN in one form, so that each way to write
/// it gets the same mask: `+` and the digits of a phone (a North American
/// number gets its country code `1`), and the 9 digits of an SSN.
pub fn normal_form(value: &str) -> Option<String> {
    let text = value.trim();
    let found = find(text);
    let [Found { span, kind }] = found.as_slice() else {
        return None;
    };
    if *span != (0..text.len()) {
        return None;
    }
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    match kind {
        Kind::Ssn | Kind::Card => Some(digits),
        Kind::Phone if !text.starts_with('+') && digits.len() == 10 => Some(format!("+1{digits}")),
        Kind::Phone => Some(format!("+{digits}")),
        Kind::Email | Kind::EncodedEmail => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The grammar of `find`.
    Strict,
    /// A superset for raw JSON bytes: a JSON escape can stand before a match.
    Loose,
}

/// Calls `each` with each match until it returns false.
fn scan(bytes: &[u8], mode: Mode, each: &mut dyn FnMut(Found) -> bool) {
    if !may_match(bytes) {
        return;
    }
    let (mut from, mut last_end) = (0, 0);
    while let Some(at) = candidate(bytes, from, mode) {
        let hit = match bytes[at] {
            b'@' => email(bytes, at, Kind::Email, mode),
            b'%' if bytes[at + 1..].starts_with(b"40") => {
                email(bytes, at, Kind::EncodedEmail, mode)
            }
            b'%' => None,
            _ => number(bytes, at, mode),
        };
        match hit.filter(|hit| hit.span.start >= last_end) {
            Some(hit) => {
                (from, last_end) = (hit.span.end, hit.span.end);
                if !each(hit) {
                    return;
                }
            }
            None => from = at + 1,
        }
    }
}

/// A condition that each match meets, found with vector search: most texts
/// fail it, and then the byte loop does not run. An email has `@` or `%40`,
/// a phone number from `+` has `+` and a digit 1 to 9, and each other match
/// has a separator after a word of 3 digits and before 2 digits (`078-05`,
/// `555-0199`). A date (`2026-12-02`) and a UUID have none.
fn may_match(bytes: &[u8]) -> bool {
    let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    let plus = |at: usize| {
        bytes
            .get(at + 1)
            .is_some_and(|b| matches!(b, b'1'..=b'9' | b'('))
    };
    // A JSON escape such as `\n` can stand before the word.
    let escape = |end: usize, len: usize| {
        end >= len && bytes[end - len] == b'\\' && escape_bytes(&bytes[end - len..]) == len
    };
    let word = |at: usize| {
        at == 0 || !bytes[at - 1].is_ascii_alphanumeric() || escape(at, 2) || escape(at, 6)
    };
    let three = |at: usize| at >= 3 && (1..=3).all(|n| digit(at - n)) && word(at - 3);
    memchr::memchr(b'@', bytes).is_some()
        || has_card(bytes)
        || memchr::memchr_iter(b'%', bytes).any(|at| bytes[at + 1..].starts_with(b"40"))
        || memchr::memchr_iter(b'+', bytes).any(plus)
        || memchr::memchr3_iter(b' ', b'-', b'.', bytes)
            .any(|at| three(at) && digit(at + 1) && digit(at + 2))
}

const DIGIT: u8 = 1;
/// A byte that joins a word: no match starts after it.
const JOINED: u8 = 2;
/// `@` and `%`, where the `@` of an email can be.
const AT: u8 = 4;
/// `+` and `(`, where a phone number can start.
const OPEN: u8 = 8;
const BACKSLASH: u8 = 16;

fn class(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => DIGIT | JOINED,
        b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'_' | b'.' | b'/' => JOINED,
        b'@' | b'%' => AT,
        b'+' | b'(' => OPEN,
        b'\\' => BACKSLASH,
        _ => 0,
    }
}

/// The next position from `from` where a match can start, or where the `@`
/// of an email can be. Most bytes are none, and this loop skips them fast.
fn candidate(bytes: &[u8], from: usize, mode: Mode) -> Option<usize> {
    let mut joined = from > 0 && class(bytes[from - 1]) & JOINED != 0;
    // Where a JSON escape such as `\n` ends: a loose scan sees a word start.
    let mut escaped = usize::MAX;
    for (at, &byte) in bytes.iter().enumerate().skip(from) {
        let class = class(byte);
        if class & AT != 0 || (class & (DIGIT | OPEN) != 0 && (!joined || at == escaped)) {
            return Some(at);
        }
        if class & BACKSLASH != 0 && mode == Mode::Loose {
            escaped = at + escape_bytes(&bytes[at..]);
        }
        joined = class & JOINED != 0;
    }
    None
}

/// The length of the JSON escape (`\n` or `\u001f`) at the start of
/// `bytes`, or 0.
fn escape_bytes(bytes: &[u8]) -> usize {
    let hex = |hex: &[u8]| hex.iter().all(u8::is_ascii_hexdigit);
    match bytes.get(1) {
        Some(b'n' | b'r' | b't' | b'b' | b'f') => 2,
        Some(b'u') if bytes.get(2..6).is_some_and(hex) => 6,
        _ => 0,
    }
}

fn ends_word(bytes: &[u8], end: usize) -> bool {
    match bytes.get(end) {
        Some(b) if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') => false,
        Some(b'.') => !bytes.get(end + 1).is_some_and(u8::is_ascii_digit),
        _ => true,
    }
}

/// The email whose `@` (or `%40`) is at `at`. The start needs no word
/// check: the local part takes every byte that can be in it, so the byte
/// before is another one. That also finds `/users/carol@corp.io`.
fn email(bytes: &[u8], at: usize, kind: Kind, mode: Mode) -> Option<Found> {
    let encoded = kind == Kind::EncodedEmail;
    // In a query, `+` is a space and `%` starts an escape.
    let local = |b: u8| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'.' | b'_' | b'-')
            || (!encoded && matches!(b, b'%' | b'+'))
    };
    // A loose scan can see an escape such as `\n` as part of the local part.
    let limit = if mode == Mode::Strict {
        LOCAL_BYTES
    } else {
        LOCAL_BYTES + 8
    };
    let mut start = at;
    while start > 0 && at - start < limit && local(bytes[start - 1]) {
        start -= 1;
    }
    let too_long = start > 0 && local(bytes[start - 1]) && mode == Mode::Strict;
    if start == at || too_long || (mode == Mode::Strict && in_authority(bytes, start)) {
        return None;
    }
    let from = at + if encoded { 3 } else { 1 };
    let domain_byte = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-');
    let run = bytes[from..]
        .iter()
        .take(DOMAIN_BYTES + 1)
        .take_while(|b| domain_byte(b));
    let mut end = from + run.count();
    // A sentence can end after an email.
    while end > from && bytes[end - 1] == b'.' {
        end -= 1;
    }
    let domain = std::str::from_utf8(&bytes[from..end]).ok()?;
    let accepted = domain.len() <= DOMAIN_BYTES
        && domain != MASK_DOMAIN
        && valid_domain(domain)
        && bytes.get(end) != Some(&b'_');
    accepted.then_some(Found {
        span: start..end,
        kind,
    })
}

/// Domains reserved for tests and examples (RFC 2606 and RFC 6761), with
/// their subdomains. An address there cannot belong to a person, and an app
/// can use one as its own sender, so it stays in clear.
pub const RESERVED_DOMAINS: &[&str] = &[
    ".test",
    ".example",
    ".invalid",
    ".localhost",
    ".example.com",
    ".example.net",
    ".example.org",
];

/// True when `domain` is a reserved domain or under one.
pub fn is_reserved_domain(domain: &str) -> bool {
    let domain = format!(".{}", domain.to_ascii_lowercase());
    RESERVED_DOMAINS.iter().any(|end| domain.ends_with(end))
}

fn valid_domain(domain: &str) -> bool {
    if is_reserved_domain(domain) {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    let Some(last) = labels.last().filter(|_| labels.len() >= 2) else {
        return false;
    };
    let file = FILE_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(last));
    labels.iter().all(|label| !label.is_empty())
        && last.len() >= 2
        && last.bytes().all(|b| b.is_ascii_alphabetic())
        && !file
}

/// True when `start` is in the user information of a URL
/// (`postgres://user:pw@db.host`), whose host is no email domain.
fn in_authority(bytes: &[u8], start: usize) -> bool {
    let window = &bytes[start.saturating_sub(256)..start];
    for (index, byte) in window.iter().enumerate().rev() {
        match byte {
            b'/' => return window[..=index].ends_with(b"://"),
            b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' => return false,
            byte if byte.is_ascii_whitespace() => return false,
            _ => {}
        }
    }
    false
}

/// A phone number, SSN, or card number that starts at `at`, where a word
/// starts. A loose scan reads raw JSON, so it also finds a card that is a
/// JSON number with a fraction or exponent.
fn number(bytes: &[u8], at: usize, mode: Mode) -> Option<Found> {
    let decimal = || decimal_card(bytes, at).filter(|_| mode == Mode::Loose);
    let (end, kind) = if bytes[at] == b'+' {
        (e164(bytes, at + 1)?, Kind::Phone)
    } else if let Some(end) = card(bytes, at).or_else(decimal) {
        (end, Kind::Card)
    } else if let Some(end) = ssn(bytes, at).filter(|&end| ends_word(bytes, end)) {
        (end, Kind::Ssn)
    } else {
        (north_american(bytes, at)?, Kind::Phone)
    };
    ends_word(bytes, end).then_some(Found {
        span: at..end,
        kind,
    })
}

fn digits(bytes: &[u8], at: usize) -> usize {
    let rest = bytes.get(at..).unwrap_or_default();
    rest.iter().take_while(|b| b.is_ascii_digit()).count()
}

/// `AAA-GG-SSSS` with dashes only. The area is not 000, 666, or 9xx, the
/// group not 00, and the serial not 0000: no SSN has them.
fn ssn(bytes: &[u8], at: usize) -> Option<usize> {
    let text = bytes.get(at..at + 11)?;
    let shape = text.iter().enumerate().all(|(index, b)| match index {
        3 | 6 => *b == b'-',
        _ => b.is_ascii_digit(),
    });
    let (area, group, serial) = (&text[..3], &text[4..6], &text[7..]);
    let valid = area != b"000" && area != b"666" && area[0] != b'9';
    (shape && valid && group != b"00" && serial != b"0000").then_some(at + 11)
}

const CARD_DIGITS: std::ops::RangeInclusive<usize> = 13..=19;

/// The longest JSON number text that the decimal card check reads: 19
/// digits, a fraction, and an exponent fit.
const NUMBER_BYTES: usize = 40;
/// 2^53. Above it an f64 does not hold each integer, so a JSON writer that
/// uses doubles (JavaScript) cannot keep the digits that it was given.
const EXACT_F64: f64 = 9_007_199_254_740_992.0;

/// True when `bytes` holds a card number at a word start, also as a JSON
/// number with a fraction or exponent. Each card has a run of 4 or more
/// digits, so the loop looks at every fourth byte and reads a run only
/// where it finds a digit.
fn has_card(bytes: &[u8]) -> bool {
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() {
            at += 4;
            continue;
        }
        let mut start = at;
        while start > 0 && is_card_byte(bytes[start - 1]) {
            start -= 1;
        }
        // A run can start with a separator: skip to its first digit.
        while start < at && !bytes[start].is_ascii_digit() {
            start += 1;
        }
        let end = (at..bytes.len())
            .find(|&i| !is_card_byte(bytes[i]))
            .unwrap_or(bytes.len());
        // Each card, also a JSON number with a fraction or an exponent, has
        // 13 digits in one run. Most runs (IDs, dates, prices) are shorter.
        // A shorter number such as `4.1e15` holds too few digits of a card.
        if end - start >= *CARD_DIGITS.start() && card_in_run(bytes, start, end) {
            return true;
        }
        at = end + 1;
    }
    false
}

/// True when a card starts at a word start in the run of card bytes from
/// `start` (a digit) to `end`.
fn card_in_run(bytes: &[u8], start: usize, end: usize) -> bool {
    let found = |p: usize| card(bytes, p).is_some() || decimal_card(bytes, p).is_some();
    let word = start == 0 || class(bytes[start - 1]) & JOINED == 0 || escaped_at(bytes, start);
    // A word of digits can stand before a card in the same run, with a
    // space between them (`qty 1 4111 1111 1111 1111`). A space is the only
    // separator that starts a word.
    let after_space = |p: usize| bytes[p - 1] == b' ' && bytes[p].is_ascii_digit();
    (word && found(start)) || (start + 1..end).any(|p| after_space(p) && found(p))
}

fn is_card_byte(byte: u8) -> bool {
    byte.is_ascii_digit() || matches!(byte, b' ' | b'-' | b'.')
}

/// The text of a JSON number whose value is a card number, which redaction
/// masks and `keep` refuses. A negative number is no card, as `-4111...` in
/// text is not. An integer is read exactly (`serde_json` holds each integer
/// up to 20 digits as a `u64`) and must meet the text rule. An f64 counts
/// only with no fraction. Up to 2^53 it is exact and meets the text rule.
/// Above 2^53 its digits are not the ones that the sender wrote, so the
/// brand prefix and length are enough and the Luhn digit is not checked.
pub fn card_number(number: &serde_json::Number) -> Option<String> {
    if let Some(value) = number.as_u64() {
        // Most numbers are short: no text is made for them.
        if !(1_000_000_000_000..10_000_000_000_000_000_000).contains(&value) {
            return None;
        }
        let text = value.to_string();
        return (card(text.as_bytes(), 0) == Some(text.len())).then_some(text);
    }
    let value = number.as_f64()?;
    let integral = value.fract() == 0.0 && (1e12..1e19).contains(&value);
    let text = integral.then(|| format!("{value:.0}"))?;
    if value <= EXACT_F64 {
        return (card(text.as_bytes(), 0) == Some(text.len())).then_some(text);
    }
    // serde_json writes such a value as `6.011111111111111e18`. With fewer
    // than 13 digits before the exponent (`6e18`) it holds too few digits
    // of a card, and the journal prefilter does not read it either.
    let written = number.to_string();
    let mantissa = written.split(['e', 'E']).next().unwrap_or_default();
    let shown = mantissa.bytes().filter(u8::is_ascii_digit).count();
    let digits: Vec<u8> = text.bytes().map(|b| b - b'0').collect();
    let long = shown >= *CARD_DIGITS.start() && CARD_DIGITS.contains(&digits.len());
    (long && brand(&digits)).then_some(text)
}

/// A JSON number at `at` with a fraction or exponent whose value is a card
/// number (`4111111111111111.0`, `4.111111111111111e15`): a Rust app that
/// holds a card as an f64 writes it so. Only raw JSON is read this way. In a
/// string, such a text is a decimal, which the text rule does not match.
fn decimal_card(bytes: &[u8], at: usize) -> Option<usize> {
    // The first digit is the first digit of the value, as in `card`.
    if !matches!(bytes.get(at)?, b'2'..=b'6' | b'8') {
        return None;
    }
    let whole = digits(bytes, at);
    let exponent = |from: usize| matches!(bytes.get(from), Some(b'e' | b'E'));
    // A price, a version, or an address has too few digits before its point
    // and no exponent. Most numbers stop here, before any parse.
    let shaped = match bytes.get(at + whole)? {
        b'.' => {
            CARD_DIGITS.contains(&whole) || exponent(at + whole + 1 + digits(bytes, at + whole + 1))
        }
        b'e' | b'E' => true,
        _ => false,
    };
    if !shaped {
        return None;
    }
    let number_byte = |b: &u8| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-');
    let len = bytes[at..]
        .iter()
        .take(NUMBER_BYTES + 1)
        .take_while(|b| number_byte(b))
        .count();
    // A longer number has the shape of a card and costs only a parse of the
    // record, which then reads its value exactly.
    if len > NUMBER_BYTES {
        return Some(at + len);
    }
    let number: serde_json::Number = std::str::from_utf8(&bytes[at..at + len])
        .ok()?
        .parse()
        .ok()?;
    card_number(&number).map(|_| at + len)
}

/// True when a JSON escape such as `\n` ends at `at`.
fn escaped_at(bytes: &[u8], at: usize) -> bool {
    [2, 6].iter().any(|&len| {
        at >= len && bytes[at - len] == b'\\' && escape_bytes(&bytes[at - len..]) == len
    })
}

/// A card number at `at`: 13 to 19 digits, bare or in groups with one kind
/// of separator (a space, `-`, or `.`), with a brand prefix and a valid Luhn
/// check digit, and not followed by more digits or a word.
fn card(bytes: &[u8], at: usize) -> Option<usize> {
    // No brand starts with 0, 1, 7, or 9, and IDs and timestamps do. Only
    // RuPay starts with 8 (`brand`).
    if !matches!(bytes.get(at)?, b'2'..=b'6' | b'8') {
        return None;
    }
    let mut digits = [0u8; 19];
    // The digits in each group. There are at most as many groups as digits.
    let mut groups = [0u8; 19];
    let (mut len, mut count, mut separator, mut end) = (0, 0, None, at);
    while let Some(&byte) = bytes.get(end) {
        if byte.is_ascii_digit() {
            *digits.get_mut(len)? = byte - b'0';
            groups[count] += 1;
            len += 1;
            end += 1;
        } else if matches!(byte, b' ' | b'-' | b'.')
            && bytes.get(end + 1).is_some_and(u8::is_ascii_digit)
            && *separator.get_or_insert(byte) == byte
        {
            count += 1;
            end += 1;
        } else {
            break;
        }
    }
    let digits = &digits[..len];
    let shaped = separator != Some(b'.') || dotted(&groups[..=count]);
    let valid = shaped && CARD_DIGITS.contains(&len) && brand(digits) && luhn(digits);
    (valid && ends_word(bytes, end)).then_some(end)
}

/// The groups of a card written with `.`: groups of 4 with a last group of
/// 1 to 4 digits, or the American Express and Diners Club forms 4-6-5 and
/// 4-6-4. Decimals, versions, and IP addresses use `.` too, and none has
/// this shape with 13 or more digits.
fn dotted(groups: &[u8]) -> bool {
    let Some((last, init)) = groups.split_last() else {
        return false;
    };
    let fours = init.len() >= 3 && init.iter().all(|&g| g == 4) && (1..=4).contains(last);
    fours || matches!(groups, [4, 6, 4 | 5])
}

/// The issuer prefixes of the card brands, with the lengths that each one
/// issues.
fn brand(digits: &[u8]) -> bool {
    // Visa, Mastercard, American Express, Discover, JCB, Diners Club,
    // UnionPay, Maestro, RuPay, Mir, Verve, Elo, Dankort, and InterPayment.
    // A brand can share a prefix with another one: Verve 506099 to 506198 is
    // in the Maestro 50 range, and Verve 650002 to 650027 and the Elo
    // prefixes 6516 and 6550 are in the Discover 65 range.
    let prefix = |n: usize| {
        digits[..n]
            .iter()
            .fold(0u32, |acc, d| acc * 10 + u32::from(*d))
    };
    let len = digits.len();
    // Maestro issues 12 to 19 digits. 12 is not taken: IDs of 12 digits
    // are common, and a 12-digit Maestro card is rare.
    let any = CARD_DIGITS.contains(&len);
    let long = (16..=19).contains(&len);
    match digits[0] {
        4 => matches!(len, 13 | 16 | 19),
        2 => match prefix(4) {
            // Mir.
            2200..=2204 => long,
            2221..=2720 => len == 16,
            _ => false,
        },
        3 => match prefix(2) {
            34 | 37 => len == 15,
            35 => long,
            30 | 36 | 38 | 39 => (14..=19).contains(&len),
            _ => false,
        },
        5 => match prefix(2) {
            51..=55 => len == 16,
            // Maestro (5018, 5020, 5038, 5893), Verve, RuPay 508, Dankort.
            50 | 56..=58 => any,
            _ => false,
        },
        6 => match prefix(2) {
            // Discover 6011 and 644 to 649, RuPay 60 and 65, UnionPay 62.
            60 | 62 | 65 => long,
            63 => (prefix(4) == 6304 && any) || (prefix(3) == 636 && long),
            64 => prefix(3) >= 644 && long,
            67 => matches!(prefix(4), 6759 | 6761..=6763) && any,
            _ => false,
        },
        // RuPay 81 and 82 issue 16 digits. An ID of 16 digits that starts
        // with 81 or 82 and has a valid Luhn digit is masked too: about 1 in
        // 450 random 16-digit IDs. A masked ID only changes in the capture,
        // and a card in clear is a PCI DSS breach.
        8 => matches!(prefix(2), 81 | 82) && len == 16,
        _ => false,
    }
}

fn luhn(digits: &[u8]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(index, &d)| {
            let d = u32::from(d);
            match index % 2 {
                0 => d,
                _ if d * 2 > 9 => d * 2 - 9,
                _ => d * 2,
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// `NXX` where N is 2 to 9: an area code or an exchange.
fn nxx(bytes: &[u8], at: usize) -> bool {
    bytes.get(at).is_some_and(|b| (b'2'..=b'9').contains(b)) && digits(bytes, at) >= 3
}

fn separator(byte: Option<&u8>) -> Option<u8> {
    byte.copied().filter(|b| matches!(b, b' ' | b'-' | b'.'))
}

/// `[1 sep] (NXX)[ ]NXX sep XXXX` or `[1 sep] NXX sep NXX sep XXXX` with one
/// separator. Ten bare digits never match: IDs have that shape.
fn north_american(bytes: &[u8], at: usize) -> Option<usize> {
    let mut p = at;
    if bytes[p] == b'1' && separator(bytes.get(p + 1)).is_some() {
        p += 2;
    }
    if bytes.get(p) == Some(&b'(') {
        (nxx(bytes, p + 1) && digits(bytes, p + 1) == 3 && bytes.get(p + 4) == Some(&b')'))
            .then_some(())?;
        p += 5;
        if bytes.get(p) == Some(&b' ') {
            p += 1;
        }
        (nxx(bytes, p) && digits(bytes, p) == 3).then_some(())?;
        separator(bytes.get(p + 3))?;
    } else {
        (nxx(bytes, p) && digits(bytes, p) == 3).then_some(())?;
        let sep = separator(bytes.get(p + 3))?;
        p += 4;
        let exchange = nxx(bytes, p) && digits(bytes, p) == 3;
        (exchange && bytes.get(p + 3) == Some(&sep)).then_some(())?;
    }
    p += 4;
    (digits(bytes, p) == 4).then_some(p + 4)
}

/// After the `+`: a first digit 1 to 9, then digit groups with at most one
/// separator between them and at most one group in parentheses, 8 to 15
/// digits. A number from `+1` stops at 11 digits, so a following word of
/// digits is not taken into it.
fn e164(bytes: &[u8], at: usize) -> Option<usize> {
    let first = *bytes.get(at)?;
    let cap = if first == b'1' { 11 } else { 15 };
    let mut count = digits(bytes, at);
    if first == b'0' || count == 0 || count > cap {
        return None;
    }
    let (mut end, mut paren) = (at + count, false);
    loop {
        let mut q = end;
        if separator(bytes.get(q)).is_some() {
            q += 1;
        }
        let open = bytes.get(q) == Some(&b'(') && !paren;
        let n = digits(bytes, q + usize::from(open));
        let close = !open || bytes.get(q + 1 + n) == Some(&b')');
        if n == 0 || !close || count + n > cap {
            break;
        }
        paren |= open;
        count += n;
        end = q + n + 2 * usize::from(open);
    }
    (count >= 8).then_some(end)
}

/// True when decoding a URL can make a match that the raw bytes lack: an
/// escaped `+`, space, parenthesis, `-`, or `.`, or `+` (a space in a query)
/// before a digit or parenthesis.
fn url_coded(bytes: &[u8]) -> bool {
    memchr::memchr2_iter(b'%', b'+', bytes).any(|at| {
        let next = bytes.get(at + 1..).unwrap_or_default();
        if bytes[at] == b'+' {
            return next
                .first()
                .is_some_and(|b| b.is_ascii_digit() || *b == b'(');
        }
        let code = |c: &[u8]| c[0] == b'2' && b"B089DE".contains(&c[1].to_ascii_uppercase());
        next.get(..2).is_some_and(code)
    })
}

/// `raw` with percent escapes decoded and, from `plus_from` on, `+` as a
/// space, as a query has it. The second vector gives, for each decoded byte
/// and for the end, the offset in `raw` where its raw form starts.
fn url_decode(raw: &[u8], plus_from: usize) -> (Vec<u8>, Vec<usize>) {
    let hex = |b: u8| char::from(b).to_digit(16);
    let (mut out, mut starts) = (Vec::with_capacity(raw.len()), Vec::new());
    let mut at = 0;
    while at < raw.len() {
        starts.push(at);
        let escape = raw.get(at + 1..at + 3).filter(|_| raw[at] == b'%');
        let value = escape.and_then(|pair| Some(hex(pair[0])? * 16 + hex(pair[1])?));
        match (raw[at], value) {
            (_, Some(value)) => {
                out.push(u8::try_from(value).unwrap_or(b'%'));
                at += 3;
            }
            (b'+', None) if at >= plus_from => {
                out.push(b' ');
                at += 1;
            }
            (byte, None) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    starts.push(raw.len());
    (out, starts)
}

#[cfg(test)]
mod tests;
