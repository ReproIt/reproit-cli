"""Secrets in free text: fixed patterns, and `name: "value"` pairs with a blocked name. The rules of
crates/capsule/src/redact/text.rs."""

from __future__ import annotations

import json
import re
from collections.abc import Callable
from functools import lru_cache
from typing import Any
from urllib.parse import quote

MASK = "[REDACTED]"
FIELDS = [
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "accesskey",
    "privatekey",
    "credential",
    "authorization",
    "cardnumber",
    "cvv",
    "ssn",
]
# Where a word starts. The last letter of an escape (`\n`, `%0A`) or of a terminal color sticks to a
# token in escaped text, and there `\b` does not match. A lookbehind here has one length.
_COLORS = "|".join(rf"(?<=\[[0-9;]{{{n}}}m)|(?<=%5[Bb][0-9;]{{{n}}}m)" for n in range(9))
START = (
    r"(?:\b|(?<=\\[abefnrtv0])|(?<=\\u[0-9A-Fa-f]{4})|(?<=\\x[0-9A-Fa-f]{2})"
    rf"|(?<=%[0-9A-Fa-f]{{2}})|{_COLORS})"
)
_SECRET_EQUALS = r"(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*"
_SECRET_VALUE = r"\\*[^\s&;\"'\\]"
# Group 1, when present, is the secret part of the match. This engine backtracks, so a pattern with
# an `end` group always matches, up to where no later start can succeed, and counts only when `end`
# is set. That keeps it linear. Each match holds a match of the short pattern before it, and
# the search for that one is much faster.
PATTERNS = [
    # The lookahead for the head keeps the search for a start fast.
    (
        re.compile(needs),
        re.compile(re.sub(r"\{start (.+?)\}", lambda m: f"(?={m[1]}){START}{m[1]}", p)),
    )
    for needs, p in (
        (
            "=",
            r"(?i)[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)="
            r"([^&\s\"']+)",
        ),
        ("://", r"://([^/\s@\"']+)@"),
        ("reproit_live_", r"{start reproit_live_}[A-Za-z0-9_-]+"),
        (
            "-----BEGIN",
            r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----"
            r"(?:.*?(?P<end>-----END [A-Z ]*PRIVATE KEY-----)|.*)",
        ),
        ("", r"(?i){start bearer}\s+([A-Za-z0-9._~+/=-]+)"),
        ("eyJ", r"{start eyJ}[A-Za-z0-9_-]+(?P<end>\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*)?"),
        # Vendor prefixes: text that sticks to the front must not hide the token.
        ("AKIA|ASIA", r"{start (?:AKIA|ASIA)}[0-9A-Z]{16}"),
        (
            "gh[pousr]_|github_pat_",
            r"(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]{16,}(?:\.[A-Za-z0-9_-]+)*",
        ),
        ("xox[abp]-|xapp-", r"(?:xox[abp]|xapp)-[A-Za-z0-9-]{10,}"),
        ("AIza", r"AIza[A-Za-z0-9_-]{30,}"),
        ("glpat-", r"glpat-[A-Za-z0-9_-]{16,}(?:\.[A-Za-z0-9_-]+)*"),
        ("npm_", r"npm_[A-Za-z0-9]{30,}"),
        ("whsec_", r"whsec_(?:[A-Za-z0-9+/=]|%2[BbFf]|%3[Dd]){16,}"),
        ("[sr]k_(?:live|test)_", r"{start (?:sk|rk)_(?:live|test)_}[A-Za-z0-9_-]+"),
        ("sk-", r"{start sk-}[A-Za-z0-9_-]{8,}"),
        ("", r"(?i){start cookie:}\s*([^\r\n]+)"),
        # `_` also starts a name, as in `client_secret=`. A leading backslash is an escaped quote.
        # The lookahead holds the whole match, so that a miss does not try each form of a start.
        (
            rf"=\s*{_SECRET_VALUE}",
            rf"(?i)(?=_?{_SECRET_EQUALS}{_SECRET_VALUE})(?:{START}|_){_SECRET_EQUALS}"
            r"(\\*[^\s&;\"'\\][^\s&;\"']*)",
        ),
    )
]
# A name, then `:` or `=`, up to the opening quote: `name='`, `"name": "`, and escaped forms.
QUOTED = re.compile(
    r"(?<![A-Za-z0-9_.-])([A-Za-z0-9_.-]++)(?:\\*[\"'])?\]?[ \t]*[:=][ \t]*(\\*)([\"'])"
)
# A whole backslash run is one step, so that a long run is not scanned again from each of them.
VALUE_STOP = re.compile(r"\\+[\"']?|[\"'\r\n]")
# Values with a secret name in a text that is only read, such as an error message: a number, a value
# without quotes, and the value of a unique column in a driver error. Record time leaves them,
# because in the code or the markup of a reply they are most often no secrets. The last two take the
# rest of the line when they fail, since no later start in it can succeed.
_NAME = r"(?<![A-Za-z0-9_.-])(?P<name>[A-Za-z0-9_.-]++)"
NUMBER = re.compile(_NAME + r"(?:\\*[\"'])?\s*[:=]\s*(?P<value>-?[0-9][0-9.]*)")
BARE = re.compile(_NAME + r"=(?P<value>\\*[^\s&;\"'\\][^\s&;\"']*)")
DRIVER = (
    re.compile(
        r"Key \((?:(?P<name>[^\r\n=]+)\)=\((?P<value>[^\r\n]+?)\) (?:already|is not|conflicts)"
        r"|[^\r\n]*)"
    ),
    re.compile(
        r"Duplicate entry '(?:(?P<value>[^\r\n]+?)' for key '(?P<name>[^'\r\n]+)'|[^\r\n]*)"
    ),
)
# Bytes in hex, as `reproit show` (`0x`) and Postgres (`\x`) write them.
HEX = re.compile(r"(0x|\\x)((?:[0-9A-Fa-f]{2}){4,})")


@lru_cache(maxsize=1024)
def field_form(name: str) -> str:
    return re.sub(r"[-_.]", "", name).lower()


def is_blocked(fields: list[str], name: str) -> bool:
    form = field_form(name)
    return any(f in form for f in fields)


def is_count(fields: list[str], name: str, value: Any) -> bool:
    """A number such as `max_tokens` or `token_count`, which only the built-in `token` matches. A
    name that ends with `token` can hold a one-time code, so it stays blocked."""
    form = field_form(name)
    number = isinstance(value, (int, float)) and not isinstance(value, bool)
    return number and not form.endswith("token") and [f for f in fields if f in form] == ["token"]


def _value_end(text: str, start: int, quote: str, depth: int) -> int:
    """The end of a quoted value whose opening quote follows `depth` backslashes: the quote with the
    same escaping, a quote of an outer string, or the end of the line, so an unterminated value is
    masked too."""
    for match in VALUE_STOP.finditer(text, start):
        stop = match.group()
        if stop[-1] in "\r\n":
            return match.start()
        if stop[-1] != quote:
            continue
        slashes = len(stop) - 1
        if slashes < depth:
            return match.start()
        if slashes % (2 * depth + 2) == depth:
            return match.end() - 1 - depth
    return len(text)


def is_secret_name(fields: list[str], name: str) -> bool:
    form = field_form(name)
    return is_blocked(fields, name) or form.endswith("pwd") or form == "reproitkey"


def _is_pin(name: str) -> bool:
    """Record time leaves a PIN, because `pin` can also be a place on a map."""
    return field_form(name).endswith("pin")


def _replace_quoted(text: str, is_secret: Callable[[str], bool], swap: Callable[[str], str]) -> str:
    """Quoted values of the names that `is_secret` takes, such as `password='a b'`."""
    out: list[str] = []
    copied = at = 0
    is_secret = lru_cache(maxsize=1024)(is_secret)
    while head := QUOTED.search(text, at):
        at = head.end()
        if not is_secret(head[1]):
            continue
        end = _value_end(text, at, head[3], len(head[2]))
        if end > at:
            out += (text[copied:at], swap(text[at:end]))
            copied = end
        at = end
    return "".join((*out, text[copied:]))


def replace(text: str, fields: list[str], swap: Callable[[str], str]) -> str:
    text = _replace_quoted(text, lambda name: is_secret_name(fields, name), swap)
    for needs, pattern in PATTERNS:
        if not needs.search(text):
            continue

        def one(match: re.Match[str], pattern: re.Pattern[str] = pattern) -> str:
            whole = match.group()
            if "end" in pattern.groupindex:
                return whole if match["end"] is None else swap(whole)
            group = min(pattern.groups, 1)
            start, end = (i - match.start() for i in match.span(group))
            return whole[:start] + swap(match[group]) + whole[end:]

        text = pattern.sub(one, text)
    return text


def mask_hex(text: str, fields: list[str]) -> str:
    """Mask bytes in hex that name a secret or hold a token, because no pattern can read them."""

    def one(match: re.Match[str]) -> str:
        plain = bytes.fromhex(match[2]).decode("utf-8", "replace")
        words = re.split(r"[^\w-]", plain)
        named = any(is_secret_name(fields, word) or _is_pin(word) for word in words)
        hides = named or replace(plain, fields, lambda _: MASK) != plain
        return match[1] + MASK if hides else match[0]

    return HEX.sub(one, text)


def _mask_named(text: str, pattern: re.Pattern[str], is_secret: Callable[[str, str], bool]) -> str:
    def one(match: re.Match[str]) -> str:
        if match["name"] is None or not is_secret(match["name"], match["value"]):
            return match[0]
        start, end = (at - match.start() for at in match.span("value"))
        return match[0][:start] + MASK + match[0][end:]

    return pattern.sub(one, text)


def mask(text: str) -> str:
    """Mask the secrets of a free text that is only read, for example in the metadata."""

    def named(name: str, value: str) -> bool:
        counts = re.fullmatch(r"-?[0-9][0-9.]*", value) and is_count(FIELDS, name, 0)
        return not counts and (is_secret_name(FIELDS, name) or _is_pin(name))

    def ends(name: str, _: str) -> bool:
        form = field_form(name)
        return is_secret_name([], form) or _is_pin(form) or form.endswith(tuple(FIELDS))

    text = mask_hex(replace(text, FIELDS, lambda _: MASK), FIELDS)
    text = _replace_quoted(text, _is_pin, lambda _: MASK)
    text = _mask_named(text, NUMBER, named)
    text = _mask_named(text, BARE, ends)
    for pattern in DRIVER:
        text = _mask_named(text, pattern, named)
    return text


def encodings(secret: str) -> set[str]:
    """The other forms of a secret: in JSON, in JSON inside JSON, and percent encoded. An app that
    got it in one form can send it in another."""
    if re.fullmatch(r"[A-Za-z0-9_.~-]*", secret):
        return set()

    def in_json(text: str) -> str:
        return json.dumps(text, ensure_ascii=False)[1:-1]

    forms = {in_json(secret), in_json(in_json(secret))}
    for upper in {quote(secret, safe=kept, errors="replace") for kept in ("", "!'()*", "/")}:
        for form in (upper, re.sub("%..", lambda pair: pair[0].lower(), upper)):
            forms |= {form, form.replace("%20", "+")}
    return forms - {secret}


def strings(value: Any, change: Callable[[str], str]) -> Any:
    if isinstance(value, str):
        return change(value)
    if isinstance(value, list):
        return [strings(v, change) for v in value]
    if isinstance(value, dict):
        return {k: strings(v, change) for k, v in value.items()}
    return value
