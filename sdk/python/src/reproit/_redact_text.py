"""Secrets in free text: the rules of `_scan`, and `name: "value"` pairs with a blocked name. The
rules of crates/capsule/src/redact/text.rs."""

from __future__ import annotations

import json
import re
from collections.abc import Callable
from functools import lru_cache
from typing import Any
from urllib.parse import quote

from . import _scan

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


def _quoted_values(text: str, is_secret: Callable[[str], bool]) -> list[_scan.Span]:
    """The quoted values of the names that `is_secret` takes, such as `password='a b'`."""
    out: list[_scan.Span] = []
    at = 0
    is_secret = lru_cache(maxsize=1024)(is_secret)
    while head := QUOTED.search(text, at):
        at = head.end()
        if not is_secret(head[1]):
            continue
        end = _value_end(text, at, head[3], len(head[2]))
        if end > at:
            out.append((at, end))
        at = end
    return out


def find(fields: list[str], reader: _scan.Reader, text: str) -> list[_scan.Span]:
    """Where the secrets of `text` are."""
    found = _quoted_values(text, lambda name: is_secret_name(fields, name))
    return found + _scan.find(text, reader)


def mask_hex(text: str, fields: list[str]) -> str:
    """Mask bytes in hex that name a secret or hold a token, because no pattern can read them."""

    def one(match: re.Match[str]) -> str:
        plain = bytes.fromhex(match[2]).decode("utf-8", "replace")
        words = re.split(r"[^\w-]", plain)
        named = any(is_secret_name(fields, word) or _is_pin(word) for word in words)
        hides = (
            named or _scan.replace(plain, find(fields, "person", plain), lambda _: MASK) != plain
        )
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

    text = _scan.replace(text, find(FIELDS, "person", text), lambda _: MASK)
    text = mask_hex(text, FIELDS)
    text = _scan.replace(text, _quoted_values(text, _is_pin), lambda _: MASK)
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
