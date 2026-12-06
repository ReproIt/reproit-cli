//! Cards inside a run of digits that is not a card as a whole (decision
//! 187): `4111 1111 1111 1111 12/25`. A sub-run is whole groups of the run
//! with one kind of separator, or one group. Two passes pick cards left to
//! right with no overlap, the longest each group starts: first the shaped
//! sub-runs (4-4-4-4 and its kin), then the others in the gaps, so a short
//! group next to a card does not join it and leave its last group in clear.
//! In text, a group of a decimal number is in no card (decision 219): two
//! groups joined by one `.` or `,`, with no other mark next to them, so a
//! dotted card (`4111.1111.1111.1111`) and a list (`1,4111...,12`) are no
//! decimal. A `,` never joins two groups of a card.
//! Bound: one read of the run into groups, one pass for the decimal marks,
//! and at most `2 * 19 * n` window steps for `n` groups, each a constant
//! from the group Luhn sums.

use std::ops::Range;

use super::{
    CARD_DIGITS, COMMA, DOUBLED, GROUPS, MARKS, Run, SHAPED, Source, dotted, is_exponent, is_word,
    separator,
};

/// Groups that most runs hold with no heap memory.
const STACK_GROUPS: usize = 32;

#[derive(Clone, Copy, Default)]
struct Group {
    start: usize,
    end: usize,
    /// The kind of the separator before the group, 0 for the first.
    kind: u8,
    /// The digits, at most 255.
    len: u8,
    /// The Luhn sum when the last digit stays, and when it is doubled.
    sums: [u32; 2],
    /// Part of a decimal number, in text.
    decimal: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Sub-runs with the groups of a card.
    Shaped,
    /// Any sub-run, outside the cards of the shaped pass.
    Free,
    /// Any sub-run, with no check of the byte before it (a JSON escape).
    Raw,
}

/// Calls `each` with each card inside the run, in order, until it returns
/// false. Returns false when `each` did.
pub(super) fn find(
    bytes: &[u8],
    start: usize,
    run: &Run,
    each: &mut dyn FnMut(Range<usize>) -> bool,
) -> bool {
    if !has_room(run) {
        return true;
    }
    with_groups(bytes, start, run, Source::Text, &mut |groups| {
        let mut shaped = Vec::new();
        picks(bytes, groups, Pass::Shaped, &[], &mut |cards| {
            shaped.push(cards);
            true
        });
        let mut cards = shaped.clone();
        picks(bytes, groups, Pass::Free, &shaped, &mut |found| {
            cards.push(found);
            true
        });
        cards.sort_by_key(|found| found.start);
        cards
            .into_iter()
            .all(|found| each(groups[found.start].start..groups[found.end - 1].end))
    })
}

/// True when a sub-run is a card, in raw JSON.
pub(super) fn any(bytes: &[u8], start: usize, run: &Run) -> bool {
    has_room(run)
        && !with_groups(bytes, start, run, Source::RawJson, &mut |groups| {
            picks(bytes, groups, Pass::Raw, &[], &mut |_| false)
        })
}

fn has_room(run: &Run) -> bool {
    run.len >= *CARD_DIGITS.start() && run.count >= 2
}

fn with_groups(
    bytes: &[u8],
    start: usize,
    run: &Run,
    source: Source,
    body: &mut dyn FnMut(&[Group]) -> bool,
) -> bool {
    let mut stack = [Group::default(); STACK_GROUPS];
    let mut heap = Vec::new();
    let (mut at, mut kind, mut count) = (start, 0, 0);
    loop {
        let mut group = Group {
            start: at,
            kind,
            ..Group::default()
        };
        let mut sums = (0_u32, 0_u32);
        while let Some(&byte) = bytes.get(at).filter(|b| b.is_ascii_digit()) {
            let digit = byte - b'0';
            sums = (
                sums.1 + u32::from(digit),
                sums.0 + DOUBLED[usize::from(digit)],
            );
            group.len = group.len.saturating_add(1);
            at += 1;
        }
        (group.end, group.sums) = (at, [sums.0, sums.1]);
        match stack.get_mut(count) {
            Some(slot) => *slot = group,
            None => heap.push(group),
        }
        count += 1;
        match separator(bytes, at, source).filter(|_| at < run.end) {
            Some((next, size)) => (kind, at) = (next, at + size),
            None => break,
        }
    }
    let groups = if heap.is_empty() {
        &mut stack[..count]
    } else {
        heap.splice(0..0, stack);
        &mut heap[..]
    };
    if source == Source::Text {
        mark_decimals(groups);
    }
    body(groups)
}

/// Marks each group of a decimal number: a chain of exactly two groups
/// joined by a mark. A chain of more is a dotted card, a version, or a list.
fn mark_decimals(groups: &mut [Group]) {
    let mut at = 0;
    while at < groups.len() {
        let chain = 1 + groups[at + 1..]
            .iter()
            .take_while(|group| group.kind & MARKS != 0)
            .count();
        if chain == 2 {
            groups[at].decimal = true;
            groups[at + 1].decimal = true;
        }
        at += chain;
    }
}

/// Calls `each` with the group range of the longest card that each group
/// starts, from left to right, outside the `taken` ranges, until it returns
/// false.
fn picks(
    bytes: &[u8],
    groups: &[Group],
    pass: Pass,
    taken: &[Range<usize>],
    each: &mut dyn FnMut(Range<usize>) -> bool,
) -> bool {
    let (mut at, mut taken) = (0, taken.iter().peekable());
    while at < groups.len() {
        while taken.next_if(|range| range.end <= at).is_some() {}
        let limit = taken.peek().map_or(groups.len(), |range| range.start);
        if at >= limit {
            at = taken.peek().map_or(groups.len(), |range| range.end);
            continue;
        }
        at = match window(bytes, &groups[at..limit], pass) {
            Some(len) if !each(at..at + len) => return false,
            Some(len) => at + len,
            None => at + 1,
        };
    }
    true
}

/// The number of groups in the longest card that starts with the first of
/// `groups`.
fn window(bytes: &[u8], groups: &[Group], pass: Pass) -> Option<usize> {
    let first = groups.first()?;
    let before = first.start.checked_sub(1).map(|i| &bytes[i]);
    let refused = first.decimal || is_word(before) || is_exponent(bytes, first.start);
    if pass != Pass::Raw && refused {
        return None;
    }
    let (mut digits, mut sums, mut lens, mut best) = (0, [0_u32; 2], [0_u8; GROUPS], None);
    let kind = groups.get(1).map_or(0, |group| group.kind);
    for (index, group) in groups.iter().enumerate() {
        // Decimal flags are only set in text, so the raw pass reads on.
        if index > 0 && (group.kind != kind || kind == COMMA || group.decimal) {
            break;
        }
        digits += usize::from(group.len);
        if digits > *CARD_DIGITS.end() {
            break;
        }
        // The earlier digits' places from the right move by this length.
        let flip = usize::from(group.len % 2);
        sums = [sums[flip] + group.sums[0], sums[1 - flip] + group.sums[1]];
        if let Some(len) = lens.get_mut(index) {
            *len = group.len;
        }
        if digits < *CARD_DIGITS.start() || !sums[0].is_multiple_of(10) {
            continue;
        }
        let count = index + 1;
        // One group alone has no separator.
        let free = count == 1 || kind & SHAPED == 0;
        let card_groups = || count <= GROUPS && dotted(&lens[..count]);
        let shaped = (pass != Pass::Shaped && free) || card_groups();
        if shaped && !is_word(bytes.get(group.end)) {
            best = Some(count);
        }
    }
    best
}
