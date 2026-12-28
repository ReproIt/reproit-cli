"""Compressed HTTP bodies, the rules of crates/capsule/src/redact/compressed.rs. Redaction reads
them decoded, within strict limits, so that a secret inside one is known. The stored bytes stay
exact: the app gets them in replay. A body that cannot be decoded can hold any secret, so then the
error message and the assert reason are masked whole.

The standard library decodes gzip and deflate, and zstd from Python 3.14. It has no br."""

from __future__ import annotations

import importlib
import time
import zlib
from collections.abc import Callable, Iterator
from typing import Any

from ._capture import body_bytes

# The most bytes that one body may decode to, also in one layer of stacked encodings.
MAX_DECODED_BYTES = 8 * 1024 * 1024
# The most bytes that all compressed bodies of one capture may decode to.
MAX_CAPTURE_DECODED_BYTES = 32 * 1024 * 1024
MAX_LAYERS = 4
# The longest time to decode the bodies of one capture, also when the caller has no limit.
MAX_DECODE_S = 2.0
# What stands for the free text of a capture whose secrets cannot all be known.
UNREADABLE = "[REDACTED] (a compressed body cannot be read, so its secrets are not known)"

_NAMES = {"gzip": "gzip", "x-gzip": "gzip", "deflate": "deflate", "br": "br", "zstd": "zstd"}
_GZIP_MAGIC = b"\x1f\x8b\x08"
_ZSTD_MAGIC = b"\x28\xb5\x2f\xfd"

Headers = list[list[str]]
Body = dict[str, str]


def _zstd() -> Any:
    try:
        return importlib.import_module("compression.zstd")
    except ImportError:
        return None


def _layers(headers: Headers, body: Body) -> list[str | None]:
    """The encodings in the order that the sender applied them, also of a gzip or zstd body that
    no header declares. None for one that is not known."""
    names = [
        name.strip().lower()
        for wanted in ("content-encoding", "transfer-encoding")
        for header, value in headers
        if header.lower() == wanted
        for name in value.split(",")
    ]
    layers = [_NAMES.get(name) for name in names if name not in ("", "identity", "chunked")]
    if layers or "b64" not in body:
        return layers
    data = body_bytes(body)
    if data.startswith(_GZIP_MAGIC):
        return ["gzip"]
    return ["zstd"] if data.startswith(_ZSTD_MAGIC) else []


def _stream(
    make: Callable[[], Any], data: bytes, limit: int, until: float, members: bool
) -> bytes | None:
    """All of `data`, or None when it is cut short or gives more than `limit` bytes. With
    `members`, each gzip member or zstd frame is read, so that none stays unread."""
    out = bytearray()
    while time.monotonic() < until:
        decoder = make()
        out += decoder.decompress(data, limit - len(out) + 1)  # 0 would mean no limit.
        if not decoder.eof or len(out) > limit:
            return None
        data = decoder.unused_data
        if not members or not data:
            return bytes(out)
    return None


def _layer(encoding: str | None, data: bytes, limit: int, until: float) -> bytes | None:
    if encoding == "gzip":
        return _stream(lambda: zlib.decompressobj(31), data, limit, until, True)
    if encoding == "deflate":
        # Most senders write the zlib form, and some write the bare stream.
        try:
            return _stream(lambda: zlib.decompressobj(15), data, limit, until, False)
        except zlib.error:
            return _stream(lambda: zlib.decompressobj(-15), data, limit, until, False)
    if encoding == "zstd" and (zstd := _zstd()):
        return _stream(zstd.ZstdDecompressor, data, limit, until, True)
    return None


def _decode(layers: list[str | None], body: Body, limit: int, until: float) -> bytes | None:
    if len(layers) > MAX_LAYERS:
        return None
    try:
        data: bytes | None = body_bytes(body)
        for encoding in reversed(layers):
            data = None if data is None else _layer(encoding, data, limit, until)
    except Exception:  # Broken bytes. Each decoder has its own error class.
        return None
    return data


def _messages(capture: dict[str, Any]) -> Iterator[tuple[Headers, Body]]:
    """Each HTTP message of `capture`: its headers and its body."""
    yield capture["request"]["headers"], capture["request"]["body"]
    if job := capture.get("job"):
        yield [], job["payload"]
    for effect in [*capture["effects"], *capture["boot"], *capture["support"]]:
        for side in (effect["call"], effect["reply"]):
            if message := side.get("http"):
                yield message["headers"], message["body"]


def read_compressed(
    capture: dict[str, Any], until: float
) -> tuple[list[tuple[Headers, str]], bool]:
    """The decoded compressed bodies, each with the headers of its message, and False when one
    cannot be read. It stops there, because the whole text is masked then."""
    texts: list[tuple[Headers, str]] = []
    until = min(until, time.monotonic() + MAX_DECODE_S)
    budget = MAX_CAPTURE_DECODED_BYTES
    for headers, body in _messages(capture):
        layers = _layers(headers, body)
        if not layers or not body.get("text", body.get("b64")):
            continue
        data = _decode(layers, body, min(budget, MAX_DECODED_BYTES), until)
        if data is not None:
            budget -= len(data)
            texts.append((headers, data.decode("utf-8", "replace")))
        elif "b64" in body:
            # A compressed stream is not valid text, so text under an encoding header was decoded.
            return texts, False
    return texts, True
