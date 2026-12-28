"""Finds secrets in free text with the rules of `patterns.json`, as
crates/capsule/src/redact/scan.rs does. The `about` of that file says what a rule means.

A view is the text with its escapes decoded, and a map from each place back to the text. Each rule
runs over a view, and the map gives the place of the secret in the text."""

from __future__ import annotations

import json
import re
from bisect import bisect_left, bisect_right
from collections.abc import Callable
from functools import lru_cache
from importlib import resources
from itertools import accumulate
from typing import Literal, NamedTuple

# "app" is the replayed app, so all next to a secret must stay, and a control character ends a
# token. "person" only reads, so a token that a control character splits is still found.
Reader = Literal["app", "person"]
Span = tuple[int, int]
# Stands for an escape in the view that is no part of a token.
_BREAK = "\x01"
# The first characters of an escape. The search for one of them is much faster than `_ESCAPE`.
_FIRST = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\\%\[]")


class Rule(NamedTuple):
    start: str
    keep: bool
    # A mark that each match holds, or nothing. A text without it needs no slow search.
    mark: str
    # The head and then the tail in one pattern, so that `re` itself skips a head that has no tail.
    # A head of the file has one length at a place, so the tail cannot make it give back a part.
    whole: re.Pattern[str]


class View(NamedTuple):
    """For each escape, its start and end in the view and in the text. Four flat lists, because one
    object for each escape makes a text full of escapes slow."""

    text: str
    starts: list[int]
    ends: list[int]
    text_starts: list[int]
    text_ends: list[int]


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
    return _compile(file["escape"]), rules


_ESCAPE, _RULES = _load()


@lru_cache(maxsize=1024)
def _decoded(escape: str) -> str:
    """The character of an escape when a token can hold it."""
    if escape == r"\/":
        return "/"
    code = int(escape.lstrip("\\ux%"), 16)
    char = chr(code)
    return char if (char.isascii() and char.isalnum()) or char in "+/=_.~-" else _BREAK


def _view(chunks: list[str], news: list[str], starts: list[int], ends: list[int]) -> View:
    """The view with `news` in the place of the escapes, which are between the `chunks`."""
    woven = [""] * (len(chunks) + len(news))
    woven[::2], woven[1::2] = chunks, news
    bounds = list(accumulate(map(len, woven)))
    return View("".join(woven), bounds[:-1:2], bounds[1::2], starts, ends)


def _views(text: str, reader: Reader) -> tuple[View, View]:
    """The decoded view, and the one that keeps each escaped character as it is."""
    if not _FIRST.search(text):
        plain = View(text, [], [], [], [])
        return plain, plain
    # The text between the escapes, then what each of the three groups of `_ESCAPE` matched. A
    # split and no loop over the matches, because a text full of escapes must stay fast.
    parts = _ESCAPE.split(text)
    chunks, controls, marks, codes = parts[::4], parts[1::4], parts[2::4], parts[3::4]
    raws = [
        control or mark or code for control, mark, code in zip(controls, marks, codes, strict=True)
    ]
    places = _view(chunks, raws, [], [])
    starts, ends = places.starts, places.ends
    drop = _BREAK if reader == "app" else ""
    kept = [drop if control else raw for control, raw in zip(controls, raws, strict=True)]
    same = View(text, starts, ends, starts, ends)
    keep = _view(chunks, kept, starts, ends) if any(controls) else same
    if not any(codes):
        return keep, keep
    new = [_decoded(code) if code else old for code, old in zip(codes, kept, strict=True)]
    return _view(chunks, new, starts, ends), keep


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
    piece = bisect_left(view.ends, at)
    return piece < len(view.ends) and view.ends[piece] == at


def _in_text(view: View, start: int, end: int) -> Span:
    if not view.starts:
        return start, end

    def place(at: int, before: int) -> int:
        if not before:
            return at
        piece = before - 1
        # An end can be inside a piece that the view holds as it is.
        if at < view.ends[piece]:
            return at + view.text_starts[piece] - view.starts[piece]
        return at - view.ends[piece] + view.text_ends[piece]

    # An escape right before the secret, or right after it, is no part of it.
    first = bisect_right(view.ends, start)
    last = bisect_left(view.starts, end)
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
