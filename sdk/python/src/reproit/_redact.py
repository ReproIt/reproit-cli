"""Record time redaction, the rules of crates/capsule/src/redact.rs. Each secret becomes
`tok_<16 hex>` (HMAC-SHA256 under a key for one capture), the same everywhere in the capture."""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import re
from collections.abc import Callable, Iterable
from typing import Any

from ._capture import call_key, dumps

MASK = "[REDACTED]"
MIN_SPREAD = 8
HEADERS = [
    "authorization",
    "cookie",
    "set-cookie",
    "proxy-authorization",
    "x-api-key",
    "x-auth-token",
    "x-csrf-token",
    "x-amz-security-token",
]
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
# Group 1, when present, is the secret part of the match.
PATTERNS = [
    re.compile(p)
    for p in (
        r"(?i)[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)="
        r"([^&\s\"']+)",
        r"://([^/\s@\"']+)@",
        r"\breproit_live_[A-Za-z0-9_-]+",
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
        r"(?i)\bbearer\s+([A-Za-z0-9._~+/=-]+)",
        r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*",
        r"\bAKIA[0-9A-Z]{16}\b",
        r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9_-]+",
        r"\bsk-[A-Za-z0-9_-]{8,}",
        r"(?i)\bcookie:\s*([^\r\n]+)",
        r"(?i)\b(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*"
        r"([^\s&;\"']+)",
    )
]

Headers = list[list[str]]
Body = dict[str, str]


def _field_form(name: str) -> str:
    return re.sub(r"[-_.]", "", name).lower()


def _replace(text: str, swap: Callable[[str], str]) -> str:
    for pattern in PATTERNS:

        def one(match: re.Match[str], group: int = min(pattern.groups, 1)) -> str:
            start, end = (i - match.start() for i in match.span(group))
            whole = match.group()
            return whole[:start] + swap(match.group(group)) + whole[end:]

        text = pattern.sub(one, text)
    return text


def mask(text: str) -> str:
    """Mask the secret patterns in free text, for example in the metadata."""
    return _replace(text, lambda _: MASK)


def _strings(value: Any, change: Callable[[str], str]) -> Any:
    if isinstance(value, str):
        return change(value)
    if isinstance(value, list):
        return [_strings(v, change) for v in value]
    if isinstance(value, dict):
        return {k: _strings(v, change) for k, v in value.items()}
    return value


class Redactor:
    def __init__(self, headers: Iterable[str] = (), fields: Iterable[str] = ()) -> None:
        self._headers = {*HEADERS, *(h.lower() for h in headers)}
        self._fields = [*FIELDS, *(f for f in map(_field_form, fields) if f)]
        self._key = os.urandom(32)
        self._found: set[str] = set()
        self._spread_list: list[str] = []

    def _token(self, secret: str) -> str:
        self._found.add(secret)
        return f"tok_{hmac.new(self._key, secret.encode(), hashlib.sha256).hexdigest()[:16]}"

    def _free(self, text: str) -> str:
        return _replace(text, self._token)

    def _blocked(self, value: Any, nested: bool = False) -> bool:
        """Replace blocked JSON fields in place. With `nested`, also inside strings that hold a
        JSON object or array, such as the body of a queue record. True when one changed."""
        changed = False
        items = value.items() if isinstance(value, dict) else enumerate(value)
        for key, item in list(items):
            if isinstance(key, str) and any(f in _field_form(key) for f in self._fields):
                if item is not None and item != "":
                    value[key] = self._token(item if isinstance(item, str) else dumps(item))
                    changed = True
            elif isinstance(item, (dict, list)):
                changed |= self._blocked(item, nested)
            elif nested and isinstance(item, str) and item.lstrip()[:1] in ("{", "["):
                try:
                    inner = json.loads(item)
                    if isinstance(inner, (dict, list)) and self._blocked(inner, nested):
                        value[key] = dumps(inner)
                        changed = True
                except (ValueError, RecursionError):
                    pass
        return changed

    def _body(self, body: Body, nested: bool = False) -> None:
        if "text" not in body:
            return
        try:
            parsed = json.loads(body["text"])
            if isinstance(parsed, (dict, list)) and self._blocked(parsed, nested):
                body["text"] = dumps(parsed)
        except (ValueError, RecursionError):
            pass  # Not JSON: only the patterns apply.
        body["text"] = self._free(body["text"])

    def _header_list(self, headers: Headers) -> None:
        for header in headers:
            name = header[0].lower()
            if name in self._headers:
                header[1] = self._blocked_header(name, header[1])
            else:
                header[1] = self._free(header[1])

    def _cookie(self, pair: str) -> str:
        name, mark, value = pair.partition("=")
        return f"{name}={self._token(value.strip())}" if mark and value.strip() else pair

    def _blocked_header(self, name: str, value: str) -> str:
        if name == "cookie":
            return ";".join(map(self._cookie, value.split(";")))
        if name == "set-cookie":
            pair, mark, attrs = value.partition(";")
            return self._cookie(pair) + mark + attrs
        scheme, _, cred = value.partition(" ")
        if scheme.isascii() and scheme.isalpha() and cred.strip():
            return f"{scheme} {self._token(cred.strip())}"
        return self._token(value)

    def _spread(self, text: str) -> str:
        for secret in self._spread_list:
            if secret in text:
                text = text.replace(secret, self._token(secret))
        return text

    def _spread_body(self, body: Body) -> None:
        if "text" in body:
            body["text"] = self._spread(body["text"])

    def _spread_headers(self, headers: Headers) -> None:
        for header in headers:
            header[1] = self._spread(header[1])

    def _longest_first(self) -> list[str]:
        return sorted((s for s in self._found if len(s) >= MIN_SPREAD), key=len, reverse=True)

    def _effect(self, effect: dict[str, Any]) -> None:
        [(protocol, call)] = effect["call"].items()
        if protocol == "http":
            self._header_list(call["headers"])
            self._spread_headers(call["headers"])
            call["url"] = self._spread(call["url"])
            self._spread_body(call["body"])
            reply = effect["reply"]["http"]
            self._spread_headers(reply["headers"])
            self._spread_body(reply["body"])
        elif protocol == "postgres":
            for step in call["steps"]:
                step["sql"] = self._spread(step["sql"])
                for param in step["params"]:
                    if param is not None:
                        self._spread_body(param)
        else:
            for arg in call["args"]:
                self._spread_body(arg)
        effect["key"] = call_key(effect["call"])

    def redact(self, capture: dict[str, Any]) -> None:
        """Replace the secrets of `capture` with placeholders and compute the call keys."""
        request, job = capture["request"], capture.get("job")
        self._header_list(request["headers"])
        self._body(request["body"])
        if job:
            self._body(job["payload"], nested=True)
        request["target"] = self._free(request["target"])
        effects = [*capture["effects"], *capture["boot"], *capture["support"]]
        for effect in effects:
            if "http" in effect["reply"]:
                self._header_list(effect["reply"]["http"]["headers"])
                self._body(effect["reply"]["http"]["body"])
        # Replay gives recorded values and auth claims to the app as it gives replies.
        ticks = capture["ticks"]
        values: list[list[Any]] = [*ticks.get("values", {}).values(), ticks["auth"]]
        for each in values:
            self._blocked(each)
            each[:] = _strings(each, self._free)
        self._spread_list = self._longest_first()
        self._spread_headers(request["headers"])
        self._spread_body(request["body"])
        if job:
            self._spread_body(job["payload"])
        request["target"] = self._spread(request["target"])
        for effect in effects:
            self._effect(effect)
        for each in values:
            each[:] = _strings(each, self._spread)
        # The error text and the assert reason reach Cloud and notices in clear.
        self._spread_list = self._longest_first()
        outcome = capture["outcome"]
        if error := outcome["error"]:
            error["message"] = self._free(self._spread(error["message"]))
            if error["frame"] is not None:
                error["frame"] = self._free(self._spread(error["frame"]))
        if "capture_reason" in outcome:
            outcome["capture_reason"] = self._free(self._spread(outcome["capture_reason"]))
