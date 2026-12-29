"""Finds secrets in free text with the rules of `patterns.json`, as
crates/capsule/src/redact/scan.rs does. The `about` of that file says what a rule means.

A view is the text with its escapes decoded, and a map from each place back to the text. Each rule
runs over a view, and the map gives the place of the secret in the text."""

from __future__ import annotations

import json
import re
from bisect import bisect_left, bisect_right
from collections.abc import Callable
from functools import cached_property, lru_cache
from importlib import resources
from itertools import accumulate
from typing import Literal, NamedTuple

# "app" is the replayed app, so all next to a secret must stay, and a control character ends a
# token. "person" only reads, so a token that a control character splits is still found.
Reader = Literal["app", "person"]
Span = tuple[int, int]
# Stands for an escape in the view that is no part of a token.
_BREAK = "\x01"
# Each escape starts with one of these. To look for them first is much faster.
_FIRST = r"(?=[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\\%\[])"


class Rule(NamedTuple):
    start: str
    keep: bool
    # A mark that each match holds, or nothing. A text without it needs no slow search.
    mark: str
    # The head and then the tail in one pattern, so that `re` itself skips a head that has no tail.
    # A head of the file has one length at a place, so the tail cannot make it give back a part.
    whole: re.Pattern[str]


class View:
    """A text with `news` in the place of the escapes `raws`, which are between the `chunks`."""

    def __init__(self, chunks: list[str], news: list[str], raws: list[str]) -> None:
        self._chunks, self._news, self._raws = chunks, news, raws
        self.text = "".join(_weave(chunks, news))

    @cached_property
    def places(self) -> tuple[list[int], list[int], list[int], list[int]]:
        """The starts and the ends of the escapes in the view, and then in the text. Only a hit
        needs them, and one object for each escape makes a text full of escapes slow."""
        view, text = (
            list(accumulate(map(len, _weave(self._chunks, parts))))
            for parts in (self._news, self._raws)
        )
        return view[:-1:2], view[1::2], text[:-1:2], text[1::2]


def _weave(chunks: list[str], parts: list[str]) -> list[str]:
    woven = [""] * (len(chunks) + len(parts))
    woven[::2], woven[1::2] = chunks, parts
    return woven


def _compile(pattern: str, ignore_case: bool = False) -> re.Pattern[str]:
    # Python writes a named group as `(?P<name>`. A lookbehind stays as it is.
    pattern = re.sub(r"\(\?<(?![=!])", "(?P<", pattern)
    return re.compile(pattern, re.IGNORECASE if ignore_case else 0)


def _load() -> tuple[re.Pattern[str], list[Rule]]:
    file = json.loads(resources.files(__package__).joinpath("patterns.json").read_bytes())
    rules = [
        Rule(
            rule["start"],
            rule.get("escapes") == "keep",
            rule["head"][-1] if rule["head"][-1] in "=:/_-" else "",
            # Not an atomic group around the head, which would turn off the fast search for it.
            _compile(f"{rule['head']}(?:{rule['tail']})", rule.get("ignore_case", False)),
        )
        for rule in file["rules"]
        if rule.get("only") != "cloud"
    ]
    return _compile(f"{_FIRST}(?:{file['escape']})"), rules


_ESCAPE, _RULES = _load()


@lru_cache(maxsize=1024)
def _decoded(escape: str) -> str:
    """The character of an escape when a token can hold it."""
    if escape == r"\/":
        return "/"
    code = int(escape.lstrip("\\ux%"), 16)
    char = chr(code)
    return char if (char.isascii() and char.isalnum()) or char in "+/=_.~-" else _BREAK


def _views(text: str, reader: Reader) -> tuple[View, View]:
    """The decoded view, and the one that keeps each escaped character as it is."""
    # The text between the escapes, then what each of the three groups of `_ESCAPE` matched. A
    # split and no loop over the matches, because a text full of escapes must stay fast.
    parts = _ESCAPE.split(text)
    chunks, controls, marks, codes = parts[::4], parts[1::4], parts[2::4], parts[3::4]
    if not controls:
        plain = View(chunks, [], [])
        return plain, plain
    raws = [
        control or mark or code for control, mark, code in zip(controls, marks, codes, strict=True)
    ]
    kept = raws
    if any(controls):
        drop = _BREAK if reader == "app" else ""
        kept = [drop if control else raw for control, raw in zip(controls, raws, strict=True)]
    keep = View(chunks, kept, raws)
    if not any(codes):
        return keep, keep
    new = [_decoded(code) if code else old for code, old in zip(codes, kept, strict=True)]
    return View(chunks, new, raws), keep


def _starts(view: View, start: str, at: int) -> bool:
    """True when a token can start at `at`. A word also starts after an escape, whose last letter
    sticks to it."""
    if start == "any" or at == 0:
        return True
    before = view.text[at - 1]
    if not (before == "_" or before.isascii() and before.isalnum()):
        return True
    if start == "part" and before == "_":
        return True
    ends = view.places[1]
    piece = bisect_left(ends, at)
    return piece < len(ends) and ends[piece] == at


def _in_text(view: View, start: int, end: int) -> Span:
    starts, ends, text_starts, text_ends = view.places
    if not ends:
        return start, end

    def place(at: int, before: int) -> int:
        if not before:
            return at
        piece = before - 1
        # An end can be inside a piece that the view holds as it is.
        if at < ends[piece]:
            return at + text_starts[piece] - starts[piece]
        return at - ends[piece] + text_ends[piece]

    # An escape right before the secret, or right after it, is no part of it.
    first = bisect_right(ends, start)
    last = bisect_left(starts, end)
    return place(start, first), place(end, last)


def find(text: str, reader: Reader) -> list[Span]:
    """Where the secrets of `text` are, rule by rule. Two of them can overlap."""
    if not text.isascii():
        # Ignoring case, `re` takes these two for the letter `i`, and the Rust engine does not.
        # Neither is anything else to a rule, and the places stay the same.
        text = text.replace("\u0130", "\u00e9").replace("\u0131", "\u00e9")
    decoded, kept = _views(text, reader)
    out: list[Span] = []
    for rule in _RULES:
        view = kept if rule.keep else decoded
        if rule.mark not in view.text:
            continue
        at = 0
        while match := rule.whole.search(view.text, at):
            start, end = match.span()
            if not _starts(view, rule.start, start):
                at = start + 1
                continue
            # The group `no` is none, and the next search starts after it.
            at = max(end, start + 1)
            names = rule.whole.groupindex
            if "no" not in names or match["no"] is None:
                secret = match.span("secret") if "secret" in names else (start, end)
                out.append(_in_text(view, *secret))
    return out


def replace(text: str, found: list[Span], swap: Callable[[str], str]) -> str:
    """Replace `found` in `text`. `swap` gets each secret, also one inside another. Secrets that
    overlap go as one."""
    if not found:
        return text
    found = sorted(set(found))
    out: list[str] = []
    copied = first = 0
    while first < len(found):
        start, end = found[first]
        after = first + 1
        while after < len(found) and found[after][0] < end:
            end = max(end, found[after][1])
            after += 1
        for part in found[first:after]:
            if part != (start, end):
                swap(text[part[0] : part[1]])
        out += (text[copied:start], swap(text[start:end]))
        copied, first = end, after
    return "".join((*out, text[copied:]))
