"""Record time redaction, the rules of crates/capsule/src/redact.rs. Each secret becomes
`tok_<16 hex>` (HMAC-SHA256 under a key for one capture), the same everywhere in the capture."""

from __future__ import annotations

import copy
import hashlib
import hmac
import json
import os
import re
import time
from collections.abc import Callable, Iterable
from typing import Any
from urllib.parse import quote, unquote_plus

from ._capture import call_key, dumps
from ._redact_text import FIELDS, MASK, field_form, is_blocked, is_count, mask, mask_hex, replace

__all__ = ["Redactor", "mask"]

PLACEHOLDER = re.compile("tok_[0-9a-f]{16}")
MIN_SPREAD = 8
# A shorter secret is masked only as a whole word. Inside other words it is most often chance.
MIN_INSIDE = 4
# With more secrets than this, one pass over a text finds those that occur in it.
MAX_SEARCHES = 32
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
# Exact names, so that a setting such as `cookieConsent` stays.
COOKIE_FIELDS = ("cookie", "cookies", "setcookie")
Headers = list[list[str]]
Body = dict[str, str]


def _utf8_len(text: str) -> int:
    return len(text.encode("utf-8", "replace"))


def _mask_pairs(text: str, fields: list[str], swap: Callable[[str], str]) -> str:
    """`name=value` pairs joined by `&` (a query or a form body) with the values of blocked names
    rewritten. Names match percent decoded. Every other byte stays."""

    def one(pair: str) -> str:
        name, _, value = pair.partition("=")
        if not value or not is_blocked(fields, unquote_plus(name)):
            return pair
        return f"{name}={swap(value)}"

    return "&".join(map(one, text.split("&")))


def _body_kind(headers: Headers) -> str:
    """`opaque` for gRPC and protobuf, whose length prefixed bytes a rewrite would break, `form`,
    or `other`."""
    value = next((v for n, v in headers if n.lower() == "content-type"), "")
    mime = value.partition(";")[0].strip().lower()
    if mime == "application/x-www-form-urlencoded":
        return "form"
    protobuf = re.fullmatch(r"application/(x-|vnd\.google\.)?protobuf", mime)
    if mime.startswith("application/grpc") or mime.endswith("+proto") or protobuf:
        return "opaque"
    return "other"


def _encodings(secret: str) -> set[str]:
    """The other forms of a secret: in JSON, in JSON inside JSON, and percent encoded. An app that
    got it in one form can send it in another."""
    if re.fullmatch(r"[A-Za-z0-9_.~-]*", secret):
        return set()

    def in_json(text: str) -> str:
        return json.dumps(text, ensure_ascii=False)[1:-1]

    forms = {in_json(secret), in_json(in_json(secret))}
    for kept in ("", "!'()*", "/"):
        upper = quote(secret, safe=kept, errors="replace")
        for form in (upper, re.sub("%..", lambda pair: pair[0].lower(), upper)):
            forms |= {form, form.replace("%20", "+")}
    return forms - {secret}


def _strings(value: Any, change: Callable[[str], str]) -> Any:
    if isinstance(value, str):
        return change(value)
    if isinstance(value, list):
        return [_strings(v, change) for v in value]
    if isinstance(value, dict):
        return {k: _strings(v, change) for k, v in value.items()}
    return value


class Redactor:
    """`redact` raises TimeoutError at `until`, a `time.monotonic()`: a function that waits for its
    capture must not wait for an input with very many secrets."""

    def __init__(
        self,
        headers: Iterable[str] = (),
        fields: Iterable[str] = (),
        until: float = float("inf"),
    ) -> None:
        self._until = until
        self._headers = {*HEADERS, *(h.lower() for h in headers)}
        self._fields = [*FIELDS, *(f for f in map(field_form, fields) if f)]
        self._key = os.urandom(32)
        self._found: dict[str, str] = {}
        # The placeholders given out, which a later rule must not take for a secret.
        self._issued: set[str] = set()
        # An encoded secret and its decoded form, which share one placeholder.
        self._alias: dict[str, str] = {}
        self._spread_list: list[str] = []
        self._spread_heads: dict[str, list[str]] = {}
        self._head_lengths: set[int] = set()

    def _token(self, secret: str) -> str:
        self._check_time()
        if secret in self._issued:
            return secret
        if (token := self._found.get(secret)) is None:
            mac = hmac.new(self._key, secret.encode("utf-8", "replace"), hashlib.sha256)
            token = self._found[secret] = f"tok_{mac.hexdigest()[:16]}"
            self._issued.add(token)
        return token

    def _pair_token(self, raw: str) -> str:
        """The placeholder of a query or form value. The app decodes it, so the decoded value is
        the secret that later calls hold."""
        secret = unquote_plus(raw)
        token = self._token(secret)
        if secret != raw and raw not in self._issued:
            self._alias[raw] = secret
            self._found[raw] = token
        return token

    def _pairs(self, text: str) -> str:
        return _mask_pairs(text, self._fields, self._pair_token)

    def _query(self, target: str) -> str:
        path, mark, query = target.partition("?")
        return path + mark + self._pairs(query) if mark else target

    def _check_time(self) -> None:
        if time.monotonic() >= self._until:
            raise TimeoutError("redaction took too long")

    def _free(self, text: str) -> str:
        self._check_time()

        def swap(raw: str) -> str:
            # In a URL, a `+` of a token stays or is encoded. It is never a space.
            return self._pair_token(raw.replace("+", "%2B")) if "%" in raw else self._token(raw)

        return replace(text, self._fields, swap)

    def _blocked(self, value: Any) -> bool:
        """Replace blocked JSON fields in place, also inside strings that hold a JSON object or
        array, such as the body of a queue record. True when one changed."""
        changed = False
        items = value.items() if isinstance(value, dict) else enumerate(value)
        for key, item in list(items):
            if isinstance(key, str) and field_form(key) in COOKIE_FIELDS:
                clean = self._cookie_field(field_form(key), item)
                changed |= clean != item
                value[key] = clean
            elif isinstance(key, str) and is_blocked(self._fields, key):
                if item is not None and item != "" and not is_count(self._fields, key, item):
                    self._list_secrets(item)
                    value[key] = self._token(item if isinstance(item, str) else dumps(item))
                    changed = True
            elif isinstance(item, (dict, list)):
                changed |= self._blocked(item)
            elif isinstance(item, str) and item.lstrip()[:1] in ("{", "["):
                try:
                    inner = json.loads(item)
                    if isinstance(inner, (dict, list)) and self._blocked(inner):
                        value[key] = dumps(inner)
                        changed = True
                except (ValueError, RecursionError):
                    pass
        return changed

    def _list_secrets(self, value: Any) -> None:
        """Find each secret inside the list or object of a blocked field. The field goes whole, but
        the app uses the values one by one."""
        if isinstance(value, dict):
            self._blocked(copy.deepcopy(value))
        for item in value if isinstance(value, list) else ():
            if isinstance(item, str) and item:
                self._token(item)
            elif isinstance(item, (int, float)) and not isinstance(item, bool):
                self._token(dumps(item))
            else:
                self._list_secrets(item)

    def _body(self, body: Body, headers: Headers | None = None) -> None:
        kind = _body_kind(headers or [])
        if "text" not in body or kind == "opaque":
            return
        try:
            parsed = json.loads(body["text"])
            if isinstance(parsed, (dict, list)) and self._blocked(parsed):
                body["text"] = dumps(parsed)
        except (ValueError, RecursionError):
            # A JSON body under a form content type, as `curl -d` sends it, is JSON above.
            if kind == "form":
                body["text"] = self._pairs(body["text"])
        body["text"] = self._free(body["text"])

    def _header_list(self, headers: Headers) -> None:
        for header in headers:
            name = header[0].lower()
            if name in self._headers:
                header[1] = self._blocked_header(name, header[1])
            else:
                header[1] = self._free(header[1])

    def _cookie_field(self, form: str, value: Any) -> Any:
        """The value of a cookie field: header text, a list of it, or values by cookie name."""
        if isinstance(value, str):
            if not value.strip():
                return value
            header = "set-cookie" if form == "setcookie" else "cookie"
            return self._blocked_header(header, value) if "=" in value else self._token(value)
        if isinstance(value, list):
            return [self._cookie_field(form, item) for item in value]
        return _strings(value, lambda text: self._token(text) if text else text)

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
        for secret in self._occurring(text):
            self._check_time()
            if secret in text:
                text = text.replace(secret, self._token(self._alias.get(secret, secret)))
        return text

    def _occurring(self, text: str) -> list[str]:
        """The secrets to look for in `text`, longest first. A search for each one is too slow for a
        body with thousands of secrets, so then their first characters are looked up at each
        position."""
        if len(self._spread_list) <= MAX_SEARCHES:
            return self._spread_list
        hits: set[str] = set()
        heads = self._spread_heads
        for start in range(0, len(text), 65_536):
            self._check_time()
            for at in range(start, min(start + 65_536, len(text))):
                for length in self._head_lengths:
                    if (same := heads.get(text[at : at + length])) is not None:
                        self._check_time()
                        hits.update(s for s in same if text.startswith(s, at))
        return sorted(hits, key=len, reverse=True)

    def _spread_body(self, body: Body, headers: Headers | None = None) -> None:
        if "text" in body and _body_kind(headers or []) != "opaque":
            body["text"] = self._spread(body["text"])

    def _spread_headers(self, headers: Headers) -> None:
        for header in headers:
            header[1] = self._spread(header[1])

    def _collect(self) -> None:
        """Set the secrets to spread, longest first, so that a secret that holds another goes
        whole."""
        # The forms of an encoded secret come from its decoded form.
        for secret in [s for s in self._found if s not in self._alias]:
            for form in _encodings(secret) - self._found.keys():
                self._alias[form] = secret
                self._found[form] = self._found[secret]
        # The minimum counts UTF-8 bytes, as in Rust, so a head can be shorter than the minimum.
        long = (s for s in self._found if _utf8_len(s) >= MIN_SPREAD)
        self._spread_list = sorted(long, key=len, reverse=True)
        self._spread_heads = {}
        for secret in self._spread_list:
            self._spread_heads.setdefault(secret[:MIN_SPREAD], []).append(secret)
        self._head_lengths = {len(head) for head in self._spread_heads}

    def _outcome_text(self, text: str) -> str:
        """The outcome text, which leaves the sealed bytes. Secrets that are too short to spread
        get one fixed mask, because the hash of an assert reason must not change with the key."""
        # Hex goes first, because a short secret can match a part of it by chance.
        text = mask_hex(self._free(self._spread(text)), self._fields)
        short = {s for s in self._found if s and _utf8_len(s) < MIN_SPREAD}
        if not short:
            return text
        lengths = sorted({len(s) for s in short}, reverse=True)

        def hit(at: int) -> int:
            for end in (at + length for length in lengths):
                if (word := text[at:end]) in short:
                    before = text[at - 1 : at].isalnum() and word[0].isalnum()
                    after = text[end : end + 1].isalnum() and word[-1].isalnum()
                    if _utf8_len(word) >= MIN_INSIDE or not (before or after):
                        return len(word)
            return 0

        out: list[str] = []
        at = 0
        while at < len(text):
            if at % 65_536 == 0:
                self._check_time()
            # The digits of a placeholder can hold a short number by chance.
            if text[at] == "t" and (token := PLACEHOLDER.match(text, at)):
                out.append(token[0])
                at = token.end()
                continue
            size = hit(at)
            out.append(MASK if size else text[at])
            at += size or 1
        return "".join(out)

    def _effect(self, effect: dict[str, Any]) -> None:
        [(protocol, call)] = effect["call"].items()
        if protocol == "http":
            self._header_list(call["headers"])
            self._spread_headers(call["headers"])
            call["url"] = self._spread(call["url"])
            self._spread_body(call["body"], call["headers"])
            reply = effect["reply"]["http"]
            self._spread_headers(reply["headers"])
            self._spread_body(reply["body"], reply["headers"])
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
        self._body(request["body"], headers=request["headers"])
        if job:
            self._body(job["payload"])
        request["target"] = self._free(self._query(request["target"]))
        effects = [*capture["effects"], *capture["boot"], *capture["support"]]
        for effect in effects:
            if "http" in effect["reply"]:
                self._header_list(effect["reply"]["http"]["headers"])
                reply = effect["reply"]["http"]
                self._body(reply["body"], headers=reply["headers"])
        # Replay gives recorded values and auth claims to the app as it gives replies.
        ticks = capture["ticks"]
        values: list[list[Any]] = [*ticks.get("values", {}).values(), ticks["auth"]]
        for each in values:
            self._blocked(each)
            each[:] = _strings(each, self._free)
        self._collect()
        self._spread_headers(request["headers"])
        self._spread_body(request["body"], request["headers"])
        if job:
            self._spread_body(job["payload"])
        request["target"] = self._spread(request["target"])
        for effect in effects:
            self._effect(effect)
        for each in values:
            each[:] = _strings(each, self._spread)
        # The error text and the assert reason reach Cloud and notices in clear.
        self._collect()
        outcome = capture["outcome"]
        if error := outcome["error"]:
            error["message"] = self._outcome_text(error["message"])
            # A frame is a place in the code and part of the fingerprint: a short match is chance.
            if error["frame"] is not None:
                error["frame"] = self._free(self._spread(error["frame"]))
        if "capture_reason" in outcome:
            outcome["capture_reason"] = self._outcome_text(outcome["capture_reason"])
