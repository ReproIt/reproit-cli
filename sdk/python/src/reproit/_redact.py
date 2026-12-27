"""Record time redaction, the rules of crates/capsule/src/redact.rs. Each secret becomes
`tok_<16 hex>` (HMAC-SHA256 under a key for one capture), the same everywhere in the capture."""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import re
import time
from collections.abc import Callable, Iterable
from typing import Any
from urllib.parse import unquote_plus

from ._capture import call_key, dumps

MASK = "[REDACTED]"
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
# Exact names, so that a setting such as `cookieConsent` stays.
COOKIE_FIELDS = ("cookie", "cookies", "setcookie")
# Group 1, when present, is the secret part of the match. This engine backtracks, so a pattern with
# an `end` group always matches, up to where no later start can succeed, and counts only when `end`
# is set. That keeps it linear.
PATTERNS = [
    re.compile(p)
    for p in (
        r"(?i)[?&](?:x-amz-[a-z0-9-]+|signature|expires|awsaccesskeyid|sig|token|access_token)="
        r"([^&\s\"']+)",
        r"://([^/\s@\"']+)@",
        r"\breproit_live_[A-Za-z0-9_-]+",
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----"
        r"(?:.*?(?P<end>-----END [A-Z ]*PRIVATE KEY-----)|.*)",
        r"(?i)\bbearer\s+([A-Za-z0-9._~+/=-]+)",
        r"\beyJ[A-Za-z0-9_-]+(?P<end>\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*)?",
        # Vendor prefixes: text that sticks to the front must not hide the token.
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}",
        r"(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]{16,}(?:\.[A-Za-z0-9_-]+)*",
        r"(?:xox[abp]|xapp)-[A-Za-z0-9-]{10,}",
        r"AIza[A-Za-z0-9_-]{30,}",
        r"glpat-[A-Za-z0-9_-]{16,}(?:\.[A-Za-z0-9_-]+)*",
        r"npm_[A-Za-z0-9]{30,}",
        r"whsec_[A-Za-z0-9+/=]{16,}",
        r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9_-]+",
        r"\bsk-[A-Za-z0-9_-]{8,}",
        r"(?i)\bcookie:\s*([^\r\n]+)",
        # `_` also starts a name, as in `client_secret=`. A leading backslash is an escaped quote.
        r"(?i)(?:\b|_)(?:password|passwd|pwd|secret|api_key|apikey|token|reproit_key)\s*=\s*"
        r"(\\*[^\s&;\"'\\][^\s&;\"']*)",
    )
]
# A name, then `:` or `=`, up to the opening quote: `name='`, `"name": "`, and escaped forms.
QUOTED = re.compile(
    r"(?<![A-Za-z0-9_.-])([A-Za-z0-9_.-]+)(?:\\*[\"'])?\]?[ \t]*[:=][ \t]*(\\*)([\"'])"
)
# A whole backslash run is one step, so that a long run is not scanned again from each of them.
VALUE_STOP = re.compile(r"\\+[\"']?|[\"'\r\n]")

Headers = list[list[str]]
Body = dict[str, str]


def _utf8_len(text: str) -> int:
    return len(text.encode("utf-8", "replace"))


def _field_form(name: str) -> str:
    return re.sub(r"[-_.]", "", name).lower()


def _is_blocked(fields: list[str], name: str) -> bool:
    form = _field_form(name)
    return any(f in form for f in fields)


def _is_count(fields: list[str], name: str, value: Any) -> bool:
    """A number such as `max_tokens` or `token_count`, which only the built-in `token` matches. A
    name that ends with `token` can hold a one-time code, so it stays blocked."""
    form = _field_form(name)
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


def _replace_quoted(text: str, fields: list[str], swap: Callable[[str], str]) -> str:
    """Quoted values of blocked names, such as `password='a b'` or `{"token":"x"}`."""
    out: list[str] = []
    copied = at = 0
    while head := QUOTED.search(text, at):
        at = head.end()
        form = _field_form(head[1])
        if not (_is_blocked(fields, head[1]) or form.endswith("pwd") or form == "reproitkey"):
            continue
        end = _value_end(text, at, head[3], len(head[2]))
        if end > at:
            out += (text[copied:at], swap(text[at:end]))
            copied = end
        at = end
    return "".join((*out, text[copied:]))


def _replace(text: str, fields: list[str], swap: Callable[[str], str]) -> str:
    text = _replace_quoted(text, fields, swap)
    for pattern in PATTERNS:

        def one(match: re.Match[str], pattern: re.Pattern[str] = pattern) -> str:
            whole = match.group()
            if "end" in pattern.groupindex:
                return whole if match["end"] is None else swap(whole)
            group = min(pattern.groups, 1)
            start, end = (i - match.start() for i in match.span(group))
            return whole[:start] + swap(match[group]) + whole[end:]

        text = pattern.sub(one, text)
    return text


def _mask_pairs(text: str, fields: list[str], swap: Callable[[str], str]) -> str:
    """`name=value` pairs joined by `&` (a query or a form body) with the values of blocked names
    rewritten. Names match percent decoded. Every other byte stays."""

    def one(pair: str) -> str:
        name, _, value = pair.partition("=")
        if not value or not _is_blocked(fields, unquote_plus(name)):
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


def mask(text: str) -> str:
    """Mask the secret patterns in free text, for example in the metadata."""
    return _replace(text, FIELDS, lambda _: MASK)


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
        self._fields = [*FIELDS, *(f for f in map(_field_form, fields) if f)]
        self._key = os.urandom(32)
        self._found: dict[str, str] = {}
        # The placeholders given out, which a later rule must not take for a secret.
        self._issued: set[str] = set()
        # A percent encoded secret and its decoded form, which share one placeholder.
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
        return _replace(text, self._fields, self._token)

    def _blocked(self, value: Any, nested: bool = False) -> bool:
        """Replace blocked JSON fields in place. With `nested`, also inside strings that hold a
        JSON object or array, such as the body of a queue record. True when one changed."""
        changed = False
        items = value.items() if isinstance(value, dict) else enumerate(value)
        for key, item in list(items):
            if isinstance(key, str) and _field_form(key) in COOKIE_FIELDS:
                clean = self._cookie_field(_field_form(key), item)
                changed |= clean != item
                value[key] = clean
            elif isinstance(key, str) and _is_blocked(self._fields, key):
                if item is not None and item != "" and not _is_count(self._fields, key, item):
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

    def _body(self, body: Body, nested: bool = False, headers: Headers | None = None) -> None:
        kind = _body_kind(headers or [])
        if "text" not in body or kind == "opaque":
            return
        try:
            parsed = json.loads(body["text"])
            if isinstance(parsed, (dict, list)) and self._blocked(parsed, nested):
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
        text = self._free(self._spread(text))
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
            self._body(job["payload"], nested=True)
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
