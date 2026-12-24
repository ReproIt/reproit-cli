"""The capture JSON of crates/record: bodies, call keys, limits, the RPIT1 seal, and metadata."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import re
from typing import Any

from ._op import MAX_BODY_BYTES
from ._tape import MAX_EFFECTS

MAX_TICKS = 100_000
MAX_REASON_BYTES = 4_000
MAX_SERVICE_BYTES = 64
MAX_TEXT = 500
MAX_FINGERPRINT = 128
# `is_timezone` in crates/record.
TIMEZONE = re.compile(r"[A-Za-z0-9+_,.<>-][A-Za-z0-9+_/,.:<>-]{0,127}")
# Unicode White_Space, which Rust splits on. `str.split` also splits on \x1c to \x1f.
_SPACE = "\t\n\x0b\x0c\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000"
_SPACES = re.compile(f"[{_SPACE}]+")
_ALNUM = re.compile(r"[A-Za-z0-9]*")


def dumps(value: Any) -> str:
    """The JSON text that serde_json writes."""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def body_of(data: bytes) -> dict[str, str]:
    try:
        return {"text": data.decode("utf-8")}
    except UnicodeDecodeError:
        return {"b64": base64.b64encode(data).decode("ascii")}


def body_bytes(body: dict[str, str]) -> bytes:
    return body["text"].encode() if "text" in body else base64.b64decode(body["b64"])


def _sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def collapse_sql(sql: str) -> str:
    return " ".join(part for part in _SPACES.split(sql) if part)


def _first_word(sql: str) -> str:
    match = _ALNUM.match(sql.lstrip(_SPACE.replace("\u2000-\u200a", "") + "("))
    return match.group() if match else ""


def _sort_query(url: str) -> str:
    base, mark, query = url.partition("?")
    return f"{base}?{'&'.join(sorted(p for p in query.split('&') if p))}" if mark else url


def call_key(call: dict[str, Any]) -> str:
    """`Call::key` of crates/record for the three protocols that are recorded in process."""
    [(protocol, c)] = call.items()
    identity: list[Any]
    if protocol == "http":
        verb = c["method"]
        digest = _sha(body_bytes(c["body"]))
        identity = ["http", verb.upper(), _sort_query(c["url"]), digest]
    elif protocol == "postgres":
        steps = c["steps"]
        first = next((s["sql"] for s in steps if s["execute"]), None)
        verb = "startup" if not steps else "prepare" if first is None else _first_word(first)
        identity = ["pg", [[collapse_sql(s["sql"]), s["params"], s["execute"]] for s in steps]]
    else:
        args = [body_bytes(a) for a in c["args"]]
        verb = args[0].decode("utf-8", "replace") if args else ""
        identity = ["redis", [a.hex() for a in args]]
    slug = "".join(ch for ch in verb.lower() if ch.isascii() and (ch.isalnum() or ch == "_"))
    prefix = "pg" if protocol == "postgres" else protocol
    return f"{prefix}:{slug[:24] or 'call'}:{_sha(dumps(identity).encode())[:12]}"


def _size(body: dict[str, str]) -> int:
    return len(body["text"].encode()) if "text" in body else len(body["b64"]) // 4 * 3


def _bodies(effect: dict[str, Any]) -> list[dict[str, str]]:
    [(protocol, call)] = effect["call"].items()
    [reply] = effect["reply"].values()
    if protocol == "http":
        return [call["body"], reply["body"]]
    if protocol == "redis":
        return [*call["args"], reply["wire"]]
    return [p for s in call["steps"] for p in s["params"] if p is not None] + [reply["wire"]]


def valid(capture: dict[str, Any]) -> bool:
    """The limits and shapes of `Capture::validate`. A capture that fails is not sealed."""
    request, outcome, ticks = capture["request"], capture["outcome"], capture["ticks"]
    service = capture.get("service")
    if not re.fullmatch(r"[A-Z]+", request["method"]) or not request["target"].startswith("/"):
        return False
    if not 100 <= outcome["status"] <= 599:
        return False
    if len(outcome.get("capture_reason", "").encode()) > MAX_REASON_BYTES:
        return False
    if service is not None and not 0 < len(service.encode()) <= MAX_SERVICE_BYTES:
        return False
    effects = [*capture["effects"], *capture["boot"], *capture["support"]]
    bodies = [request["body"], *(b for e in effects for b in _bodies(e))]
    bodies += [capture["job"]["payload"]] if "job" in capture else []
    if len(effects) > MAX_EFFECTS or any(_size(b) > MAX_BODY_BYTES for b in bodies):
        return False
    values = ticks.get("values", {}).values()
    count = sum(len(ticks[k]) for k in ("clock", "rand", "uuid", "env", "auth"))
    if count + sum(len(v) for v in values) > MAX_TICKS:
        return False
    return all(len(dumps(v).encode()) <= MAX_BODY_BYTES for each in values for v in each)


def seal(key: bytes, plain: bytes) -> bytes:
    """`RPIT1`, a random 24 byte nonce, and the XChaCha20-Poly1305 ciphertext."""
    from nacl.bindings import crypto_aead_xchacha20poly1305_ietf_encrypt as encrypt

    nonce = os.urandom(24)
    return b"RPIT1" + nonce + encrypt(plain, None, nonce, key)


def route_shape(target: str) -> str:
    """The path with each ID segment replaced by `:id`, so that cooldown groups them."""

    def is_id(part: str) -> bool:
        if re.fullmatch(r"[0-9]+|[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}", part):
            return True
        if len(part) < 16:
            return False
        mixed = re.fullmatch(r"[A-Za-z0-9]+", part) and re.search(r"[0-9]", part)
        return bool(re.fullmatch(r"[0-9a-fA-F]+", part) or mixed)

    return "/".join(":id" if is_id(p) else p for p in target.split("?")[0].split("/"))


def metadata(capture: dict[str, Any], mask: Any) -> dict[str, Any]:
    """The redacted metadata of `POST /v1/captures`, as crates/capsule/src/metadata.rs."""

    def clean(text: str, limit: int | None = None) -> str:
        return str(mask(text))[:limit]

    request, outcome = capture["request"], capture["outcome"]
    path = request["target"].split("?")[0]
    job = capture.get("job")
    route = clean(f"job:{job['name']}" if job else f"{request['method']} {path}", MAX_TEXT)
    error, status = outcome["error"], outcome["status"]
    reason = outcome.get("capture_reason")
    reason = clean(reason) if reason is not None and error is None else None
    if error:
        fingerprint = f"{error['kind']}@{error['frame'] or route}"
    elif reason is not None:
        stable = re.sub(r"tok_[0-9a-f]{16}", "tok_", reason)
        fingerprint = f"assertion:{_sha(stable.encode())[:12]}@{route}"
    else:
        fingerprint = f"{status}@{route}"
    kind = error["kind"] if error else None if reason is None else "assertion"
    message = error["message"] if error else reason
    return {
        "id": capture["id"],
        "error_fingerprint": clean(fingerprint, MAX_FINGERPRINT),
        "status": capture["status"],
        "service": capture.get("service"),
        "trace_id": capture.get("trace_id"),
        "http_status": status,
        "route": route,
        "error_kind": None if kind is None else clean(kind, MAX_TEXT),
        "error_message": None if message is None else clean(message, MAX_TEXT),
        "origin": "recorded",
        "kind": "failure",
        "name": None,
    }
