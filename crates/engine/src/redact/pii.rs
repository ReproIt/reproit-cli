//! Pattern masking of personal data in text that no field rule names:
//! emails, phone numbers, US social security numbers, and payment card
//! numbers. Trial 9 found them in clear in free text (`"gift_message"`) and
//! in URL-encoded queries, and trial 10 found a card number in clear.
//!
//! The detector is one pass over bytes with no backtracking beyond a few
//! bytes. Each match other than a card must stand alone: the byte before
//! it is not ASCII alphanumeric and not `-`, `_`, `.`, or `/`, and the byte
//! after it is not alphanumeric, `-`, or `_`, and not `.` before a digit.
//! So IDs, versions, dates, and IP addresses do not match. An email is the
//! exception at the start: its local part takes all the bytes it can, so it
//! also matches after `/` (`/users/carol@corp.io`). A card number has its
//! own rule (`card`): any run of 13 to 19 digits that passes the Luhn check.
//! Each text is also read URL-decoded, as an app reads a form body or a
//! query (`4111+1111+1111+1111`, `card%3D4111111111111111`, trial 14).

use std::ops::Range;

use reproit_record::limits::BODY_BYTES;

mod card;
mod redactor;

pub use card::card_number;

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

/// The personal data in `text`, in order, at most `MATCHES_PER_TEXT`. The
/// matches are ASCII, so each span of valid UTF-8 is on char boundaries. A
/// match in the decoded text has the span of its raw form, and an email
/// with an escape in it is an `EncodedEmail`, whose value is `url_text`.
pub fn find(text: &str) -> Vec<Found> {
    let bytes = text.as_bytes();
    if bytes.len() > TEXT_BYTES {
        return Vec::new();
    }
    let mut found = find_plain(bytes);
    if url_coded(bytes) {
        let (decoded, starts) = url_decode(bytes, 0);
        for hit in find_plain(&decoded) {
            let span = starts[hit.span.start]..starts[hit.span.end];
            let kind = match hit.kind {
                Kind::Email if bytes[span.clone()] != decoded[hit.span] => Kind::EncodedEmail,
                kind => kind,
            };
            found.push(Found { span, kind });
        }
    }
    disjoint(found)
}

/// The matches in `bytes` as they are.
fn find_plain(bytes: &[u8]) -> Vec<Found> {
    let (mut found, mut cards) = (Vec::new(), 0);
    scan(bytes, Mode::Strict, &mut |hit| {
        found.push(hit);
        found.len() < MATCHES_PER_TEXT
    });
    card::find(bytes, &mut |hit| {
        found.push(hit);
        cards += 1;
        cards < MATCHES_PER_TEXT
    });
    found
}

/// The matches in order with no overlap: a card run can hold a phone number
/// (`+86 138 0013 8000`). The earlier match stays, and either one masks.
fn disjoint(mut found: Vec<Found>) -> Vec<Found> {
    found.sort_by_key(|hit| hit.span.start);
    let mut end = 0;
    found.retain(|hit| {
        let alone = hit.span.start >= end;
        end = end.max(hit.span.end);
        alone
    });
    found.truncate(MATCHES_PER_TEXT);
    found
}

/// The decoded text of a URL-encoded value, with `+` as a space.
pub fn url_text(raw: &str) -> String {
    String::from_utf8_lossy(&url_decoded(raw.as_bytes(), 0)).into_owned()
}

/// True when a journal record (JSON bytes) can hold personal data. It finds
/// all that `find` finds in the strings of the record, also after a JSON
/// escape such as `\n` before a match, and in URL-encoded form (`%2B1+212`).
/// A false hit only costs a parse.
pub fn has_any(bytes: &[u8]) -> bool {
    if bytes.len() > RECORD_BYTES {
        return true;
    }
    let any = |bytes: &[u8]| {
        let mut any = card::has_card(bytes);
        if !any {
            scan(bytes, Mode::Loose, &mut |_| {
                any = true;
                false
            });
        }
        any
    };
    any(bytes) || (url_coded(bytes) && any(&url_decoded(bytes, 0)))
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
    // An encoded form (`%2B1+212+555+0199`) has the digits of its value.
    let value = url_text(text);
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    let plus = text.starts_with('+') || value.starts_with('+');
    match kind {
        Kind::Ssn | Kind::Card => Some(digits),
        Kind::Phone if !plus && digits.len() == 10 => Some(format!("+1{digits}")),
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
            _ => number(bytes, at),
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

/// A phone number or SSN that starts at `at`, where a word starts.
fn number(bytes: &[u8], at: usize) -> Option<Found> {
    let (end, kind) = if bytes[at] == b'+' {
        (e164(bytes, at + 1)?, Kind::Phone)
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
/// escaped `+`, space, parenthesis, `-`, or `.`, an escape before a digit
/// (`%3D4111`, where the `D` joins the digits to a word), or `+` (a space
/// in a query) before a digit or parenthesis.
fn url_coded(bytes: &[u8]) -> bool {
    memchr::memchr2_iter(b'%', b'+', bytes).any(|at| {
        let next = bytes.get(at + 1..).unwrap_or_default();
        if bytes[at] == b'+' {
            return next
                .first()
                .is_some_and(|b| b.is_ascii_digit() || *b == b'(');
        }
        let code = |c: &[u8]| c[0] == b'2' && b"B089DE".contains(&c[1].to_ascii_uppercase());
        next.get(..2).is_some_and(code) || next.get(2).is_some_and(u8::is_ascii_digit)
    })
}

/// `raw` with percent escapes decoded and, from `plus_from` on, `+` as a
/// space, as a query has it. The second vector gives, for each decoded byte
/// and for the end, the offset in `raw` where its raw form starts.
fn url_decode(raw: &[u8], plus_from: usize) -> (Vec<u8>, Vec<usize>) {
    let mut starts = Vec::with_capacity(raw.len() + 1);
    let out = decode_each(raw, plus_from, |at| starts.push(at));
    starts.push(raw.len());
    (out, starts)
}

/// `raw` decoded as `url_decode` decodes it, without the offsets. The
/// journal prefilter needs only the bytes, and a time with an offset
/// (`+00:00`) makes it decode most records with a database time.
fn url_decoded(raw: &[u8], plus_from: usize) -> Vec<u8> {
    decode_each(raw, plus_from, |_| {})
}

/// Decodes `raw` and calls `start` with the offset in `raw` of each decoded
/// byte.
fn decode_each(raw: &[u8], plus_from: usize, mut start: impl FnMut(usize)) -> Vec<u8> {
    let hex = |b: u8| char::from(b).to_digit(16);
    let mut out = Vec::with_capacity(raw.len());
    let mut at = 0;
    while at < raw.len() {
        start(at);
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
    out
}

#[cfg(test)]
mod tests;
