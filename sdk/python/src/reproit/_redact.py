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
from collections.abc import Set as AbstractSet
from functools import lru_cache, partial
from typing import Any
from urllib.parse import unquote_plus

from . import _scan
from ._capture import call_key, dumps
from ._redact_claims import claims
from ._redact_compressed import UNREADABLE, read_compressed
from ._redact_json import Edit, edit_json
from ._redact_text import (
    FIELDS,
    MASK,
    encodings,
    field_form,
    find,
    is_blocked,
    is_count,
    is_secret_name,
    mask,
    mask_hex,
    strings,
)

__all__ = ["Redactor", "mask"]

PLACEHOLDER = re.compile("tok_[0-9a-f]{16}")
MIN_SPREAD = 8
# A shorter secret is masked only as a whole word. Inside other words it is most often chance.
MIN_INSIDE = 4
# With more secrets than this, one pass over a text replaces those that occur in it.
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


def _can_spread(text: str) -> bool:
    """True for a text of the minimum size. A long one needs no copy to count its bytes."""
    return len(text) >= MIN_SPREAD or _utf8_len(text) >= MIN_SPREAD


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
        # The second pass sees most texts again.
        self._find = lru_cache(maxsize=64)(partial(find, self._fields, "app"))
        self._key = os.urandom(32)
        self._found: dict[str, str] = {}
        # The placeholders given out, which a later rule must not take for a secret.
        self._issued: set[str] = set()
        # An encoded secret and its decoded form, which share one placeholder.
        self._alias: dict[str, str] = {}
        # The secrets whose other forms are in `_found`. A secret can be as long as a body.
        self._encoded: set[str] = set()
        self._whole: set[str] = set()
        # Secrets inside a text that holds JSON, which stay there. The app can use that text as it
        # is, so a rewrite would break replay. Only the outcome text loses them.
        self._inner: set[str] = set()
        # The first pass finds the secrets and leaves each text as it is.
        self._collecting = False
        self._spread_list: list[str] = []
        self._spread_heads: dict[str, list[int]] = {}
        self._head_lengths: set[int] = set()

    def _token(self, secret: str) -> str:
        self._check_time()
        if secret in self._issued:
            return secret
        if (token := self._found.get(secret)) is None:
            mac = hmac.new(self._key, secret.encode("utf-8", "replace"), hashlib.sha256)
            token = self._found[secret] = f"tok_{mac.hexdigest()[:16]}"
            self._issued.add(token)
        return secret if self._collecting else token

    def _note(self, secret: str) -> str:
        if secret not in self._issued:
            self._inner.add(secret)
        return secret

    def _encoded_token(self, raw: str, secret: str) -> str:
        if secret == raw or raw in self._issued:
            return self._token(raw)
        # The rule that found it first knows best what a `+` means.
        if self._collecting and raw in self._alias:
            return raw
        token = self._token(secret)
        self._alias[raw] = secret
        self._found[raw] = self._found.get(secret, secret)
        return raw if self._collecting else token

    def _pairs(self, text: str) -> str:
        # The app decodes each value, so the decoded value is the secret that later calls hold.
        return _mask_pairs(
            text, self._fields, lambda raw: self._encoded_token(raw, unquote_plus(raw))
        )

    def _query(self, target: str) -> str:
        path, mark, query = target.partition("?")
        return path + mark + self._pairs(query)

    def _check_time(self) -> None:
        if time.monotonic() >= self._until:
            raise TimeoutError("redaction took too long")

    def _free(self, text: str, nested: bool = False) -> str:
        """Replace the secret patterns in `text`, and in JSON also the texts of the blocked fields.
        `nested` is for a queue event, whose messages are JSON in strings: there each scalar under
        a blocked name is replaced. Elsewhere the numbers and lists in such a string stay."""
        self._check_time()
        if (edited := edit_json(text, self._field_edit(nested))) is not None:
            return edited

        # In a URL, a `+` of a token stays or is encoded. It is never a space.
        def swap(raw: str) -> str:
            return self._encoded_token(raw, unquote_plus(raw.replace("+", "%2B")))

        return _scan.replace(text, self._find(text), swap)

    def _field_edit(self, nested: bool) -> Edit:
        hide = self._token if nested else self._note

        def edit(names: list[str], value: str | int | float, in_list: bool) -> str | None:
            text = value if isinstance(value, str) else dumps(value)
            name = names[-1] if names else ""
            hidden = text
            if cookie := next((f for f in map(field_form, names) if f in COOKIE_FIELDS), None):
                hidden = self._cookie_field(cookie, text, hide)
            elif text and not is_count(self._fields, name, value):
                if isinstance(value, str) and not in_list and is_secret_name(self._fields, name):
                    return self._token(text)
                if any(is_blocked(self._fields, n) for n in (names if nested else [name])):
                    hidden = hide(text)
            if hidden != text or not isinstance(value, str):
                return hidden if hidden != text else None
            return self._free(text, nested)

        return edit

    def _blocked(self, value: Any, fields: list[str] | None = None) -> bool:
        """Replace blocked JSON fields in place. True when one changed."""
        fields = self._fields if fields is None else fields
        changed = False
        items = value.items() if isinstance(value, dict) else enumerate(value)
        for key, item in list(items):
            if isinstance(key, str) and field_form(key) in COOKIE_FIELDS:
                clean = self._cookie_field(field_form(key), item, self._token)
                changed |= clean != item
                value[key] = clean
            elif isinstance(key, str) and is_blocked(fields, key):
                if item is not None and item != "" and not is_count(fields, key, item):
                    self._list_secrets(item)
                    value[key] = self._token(item if isinstance(item, str) else dumps(item))
                    changed = True
            elif isinstance(item, (dict, list)):
                changed |= self._blocked(item, fields)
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

    def _body(self, body: Body, nested: bool = False, headers: Headers | None = None) -> None:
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
        body["text"] = self._free(body["text"], nested)

    def _header_list(self, headers: Headers) -> None:
        for header in headers:
            name = header[0].lower()
            if name in self._headers:
                header[1] = self._blocked_header(name, header[1], self._token)
            else:
                header[1] = self._free(header[1])

    def _cookie_field(self, form: str, value: Any, swap: Callable[[str], str]) -> Any:
        """The value of a cookie field: header text, a list of it, or values by cookie name."""
        if isinstance(value, str):
            if not value.strip():
                return value
            header = "set-cookie" if form == "setcookie" else "cookie"
            return self._blocked_header(header, value, swap) if "=" in value else swap(value)
        if isinstance(value, list):
            return [self._cookie_field(form, item, swap) for item in value]
        return strings(value, lambda text: swap(text) if text else text)

    def _cookie(self, pair: str, swap: Callable[[str], str]) -> str:
        name, mark, value = pair.partition("=")
        return f"{name}={swap(value.strip())}" if mark and value.strip() else pair

    def _blocked_header(self, name: str, value: str, swap: Callable[[str], str]) -> str:
        if name == "cookie":
            return ";".join(self._cookie(pair, swap) for pair in value.split(";"))
        if name == "set-cookie":
            pair, mark, attrs = value.partition(";")
            return self._cookie(pair, swap) + mark + attrs
        scheme, _, cred = value.partition(" ")
        if scheme.isascii() and scheme.isalpha() and cred.strip():
            return f"{scheme} {swap(cred.strip())}"
        return swap(value)

    def _spread(self, text: str) -> str:
        """Replace the found secrets. The app can send on a string of a body as it is, so a string
        has the same result inside the body and alone."""

        def edit(_names: list[str], value: str | int | float, _in_list: bool) -> str | None:
            text = value if isinstance(value, str) else dumps(value)
            edited = self._spread(text)
            return edited if edited != text else None

        # A secret can be a JSON text itself, which goes whole.
        if text in self._whole:
            return self._found[text]
        if (edited := edit_json(text, edit)) is not None:
            return edited
        if len(self._spread_list) > MAX_SEARCHES:
            return self._scan(text)
        for secret in self._spread_list:
            self._check_time()
            if secret in text:
                text = text.replace(secret, self._found[secret])
        return text

    def _spread_value(self, value: Any) -> Any:
        if isinstance(value, dict):
            return {key: self._spread_value(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self._spread_value(item) for item in value]
        if isinstance(value, (int, float)) and not isinstance(value, bool):
            text = self._spread(dumps(value))
            return value if text == dumps(value) else text
        return self._spread(value) if isinstance(value, str) else value

    def _scan(self, text: str) -> str:
        """Replace many secrets in one pass, the longest one at each place. Thousands of secrets can
        have the same start, but they have few lengths."""
        out: list[str] = []
        copied = at = 0
        while at < len(text):
            if at % 1024 == 0:
                self._check_time()
            for head in self._head_lengths:
                lengths = self._spread_heads.get(text[at : at + head], ())
                end = next((at + n for n in lengths if text[at : at + n] in self._whole), at)
                if end > at:
                    out += (text[copied:at], self._found[text[at:end]])
                    copied = end
                    break
            else:
                end = at + 1
            at = end
        return "".join((*out, text[copied:]))

    def _spread_body(self, body: Body, headers: Headers | None = None) -> None:
        if "text" in body and _body_kind(headers or []) != "opaque":
            body["text"] = self._spread(body["text"])

    def _spread_headers(self, headers: Headers) -> None:
        for header in headers:
            header[1] = self._spread(header[1])

    def _collect(self, outcome: bool = False, left: AbstractSet[str] = frozenset()) -> None:
        """Set the secrets to spread, longest first, so that a secret that holds another goes
        whole."""
        # The forms of an encoded secret come from its decoded form.
        for secret in [s for s in self._found if s not in self._alias and s not in self._encoded]:
            self._encoded.add(secret)
            for form in encodings(secret):
                if form not in self._found:
                    self._alias[form] = secret
                    self._found[form] = self._found[secret]
        # The minimum counts UTF-8 bytes, as in Rust, so a head can be shorter than the minimum.
        # An app gets a short secret decoded, where it stays, so its longer encoded form stays too,
        # except in the outcome text.
        long = (
            s
            for s in self._found
            if _can_spread(s)
            and (outcome or _can_spread(self._alias.get(s, s)))
            and self._alias.get(s, s) not in left
        )
        self._spread_list = sorted(long, key=len, reverse=True)
        self._spread_heads = {}
        for secret in self._spread_list:
            lengths = self._spread_heads.setdefault(secret[:MIN_SPREAD], [])
            if len(secret) not in lengths:
                lengths.append(len(secret))
        self._whole = set(self._spread_list)
        self._head_lengths = {len(head) for head in self._spread_heads}

    def _outcome_text(self, text: str) -> str:
        """The outcome text, which leaves the sealed bytes. Secrets that are too short to spread
        get one fixed mask, because the hash of an assert reason must not change with the key."""
        # Hex goes first, because a short secret can match a part of it by chance.
        text = mask_hex(self._free(self._spread(text)), self._fields)
        short = {s for s in self._found if s and not _can_spread(s)}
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

    def _received(self, capture: dict[str, Any]) -> None:
        """Apply the field and pattern rules to all that replay gives the app."""
        request, job = capture["request"], capture.get("job")
        self._header_list(request["headers"])
        self._body(request["body"], headers=request["headers"])
        if job:
            self._body(job["payload"], nested=True)
        request["target"] = self._free(self._query(request["target"]))
        for effect in [*capture["effects"], *capture["boot"], *capture["support"]]:
            if reply := effect["reply"].get("http"):
                self._header_list(reply["headers"])
                self._body(reply["body"], headers=reply["headers"])
        ticks = capture["ticks"]
        for each in ticks.get("values", {}).values():
            self._blocked(each)
            each[:] = strings(each, self._free)

    def _compressed(self, capture: dict[str, Any]) -> bool:
        """Find the secrets inside compressed bodies. The bytes stay as they are, so these are
        `_inner` secrets. False when a body cannot be read."""
        texts, readable = read_compressed(capture, self._until)
        for headers, text in texts:
            reader = Redactor(self._headers, self._fields, self._until)
            reader._body({"text": text}, headers=headers)
            self._inner |= {*reader._found, *reader._inner}
            self._alias.update(reader._alias)
        return readable

    def redact(self, capture: dict[str, Any]) -> None:
        """Replace the secrets of `capture` with placeholders and compute the call keys."""
        # First only find the secrets. All texts then lose them in the same order, so a text that
        # the app got and sent on is the same in both places, also when two secrets overlap.
        self._collecting = True
        self._received(copy.deepcopy(capture))
        others = set(self._found)
        claims(self, copy.deepcopy(capture["ticks"]["auth"]))
        # Secrets that only a claim name gave away stay in the claims.
        claim_only = set(self._found) - others
        self._collecting = False
        self._collect()
        request, job, ticks = capture["request"], capture.get("job"), capture["ticks"]
        self._spread_headers(request["headers"])
        self._spread_body(request["body"], request["headers"])
        if job:
            self._spread_body(job["payload"])
        request["target"] = self._spread(request["target"])
        for effect in [*capture["effects"], *capture["boot"], *capture["support"]]:
            self._effect(effect)
        for each in ticks.get("values", {}).values():
            each[:] = self._spread_value(each)
        self._collect(left=claim_only)
        ticks["auth"][:] = self._spread_value(ticks["auth"])
        self._collect()
        self._received(capture)
        claims(self, ticks["auth"])
        readable = self._compressed(capture)
        # The error text and the assert reason reach Cloud and notices in clear.
        for secret in self._inner:
            self._token(secret)
        self._collect(outcome=True)
        outcome = capture["outcome"]
        if error := outcome["error"]:
            error["message"] = self._outcome_text(error["message"])
            # A frame is a place in the code and part of the fingerprint: a short match is chance.
            if error["frame"] is not None:
                error["frame"] = self._free(self._spread(error["frame"]))
        if "capture_reason" in outcome:
            outcome["capture_reason"] = self._outcome_text(outcome["capture_reason"])
        if not readable:
            if error:
                error["message"] = UNREADABLE
            if "capture_reason" in outcome:
                outcome["capture_reason"] = UNREADABLE
