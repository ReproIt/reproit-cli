//! Cards inside a run of digits that is not a card as a whole (decision
//! 187): `4111 1111 1111 1111 12/25` and `/cards/4111111111111111/2`.
//!
//! A sub-run is whole groups of the run, next to each other, with one kind
//! of separator between them, or one group alone. It is a card when it
//! meets the card rules (13 to 19 digits, the Luhn check, and the shape of a
//! card after `.`, `/`, or a run of spaces) and no letter or `_` touches
//! it. The other bytes of the run stay.
//!
//! Two passes pick the cards, each from left to right with no overlap, and
//! each takes the longest card that a group starts. The first pass takes
//! sub-runs with the groups of a card (4-4-4-4 and its kin), and the second
//! takes the others in the gaps. So a short group next to a card
//! (`1.2.3.4 5555 5555 5555 4444`) does not join it and leave its last
//! group in clear.
//!
//! Bound: the run is read once into groups. A window has at most 19
//! digits, so at most 19 groups, and each group starts at most 19 windows
//! in a pass. Each window costs a constant: its Luhn sum comes from sums of
//! whole groups. So a run of `n` groups costs one read of its bytes and at
//! most `2 * 19 * n` window steps in `find` (`19 * n` in `any`). The groups
//! of a run longer than 32 groups go on the heap, 32 bytes for each group.
//! A run with fewer than 13 digits or with one group has no sub-run to
//! test, and costs nothing here.

use std::ops::Range;

use super::{CARD_DIGITS, DOUBLED, GROUPS, Run, SHAPED, dotted, is_word, separator};

/// Groups that a run of most texts holds with no heap memory.
const STACK_GROUPS: usize = 32;

#[derive(Clone, Copy, Default)]
struct Group {
    start: usize,
    end: usize,
    /// The kind of the separator before the group, 0 for the first.
    kind: u8,
    /// The digits, at most 255.
    len: u8,
    /// The Luhn sum of the group's digits when its last digit stays, and
    /// when it is doubled.
    sums: [u32; 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Sub-runs with the groups of a card.
    Shaped,
    /// Any sub-run, outside the cards of the shaped pass.
    Free,
    /// Any sub-run, with no check of the byte before it: raw JSON can end
    /// a JSON escape there.
    Raw,
}

/// Calls `each` with each card inside the run from `start`, in order, until
/// it returns false. Returns false when `each` did.
pub(super) fn find(
    bytes: &[u8],
    start: usize,
    run: &Run,
    each: &mut dyn FnMut(Range<usize>) -> bool,
) -> bool {
    if !has_room(run) {
        return true;
    }
    with_groups(bytes, start, run, &mut |groups| {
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

/// True when a sub-run of the run from `start` is a card, in raw JSON.
pub(super) fn any(bytes: &[u8], start: usize, run: &Run) -> bool {
    has_room(run)
        && !with_groups(bytes, start, run, &mut |groups| {
            picks(bytes, groups, Pass::Raw, &[], &mut |_| false)
        })
}

fn has_room(run: &Run) -> bool {
    run.len >= *CARD_DIGITS.start() && run.count >= 2
}

/// Reads the groups of the run and calls `body` with them.
fn with_groups(
    bytes: &[u8],
    start: usize,
    run: &Run,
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
        match separator(bytes, at).filter(|_| at < run.end) {
            Some((next, size)) => (kind, at) = (next, at + size),
            None => break,
        }
    }
    if heap.is_empty() {
        body(&stack[..count])
    } else {
        heap.splice(0..0, stack);
        body(&heap)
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
    if pass != Pass::Raw && is_word(first.start.checked_sub(1).map(|i| &bytes[i])) {
        return None;
    }
    let (mut digits, mut sums, mut lens, mut best) = (0, [0_u32; 2], [0_u8; GROUPS], None);
    let kind = groups.get(1).map_or(0, |group| group.kind);
    for (index, group) in groups.iter().enumerate() {
        if index > 0 && group.kind != kind {
            break;
        }
        digits += usize::from(group.len);
        if digits > *CARD_DIGITS.end() {
            break;
        }
        // The digits of this group come after the earlier ones, so their
        // places from the right move by its length.
        let flip = usize::from(group.len % 2);
        sums = [sums[flip] + group.sums[0], sums[1 - flip] + group.sums[1]];
        if let Some(len) = lens.get_mut(index) {
            *len = group.len;
        }
        // Most windows fail the length or the Luhn check: the shape and the
        // bytes around are read only after both pass.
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
