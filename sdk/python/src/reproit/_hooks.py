"""Process-wide hooks: clock, random, UUID, and the outbound op header."""

from __future__ import annotations

import datetime as _dt
import http.client
import random
import sys
import time
import uuid
from typing import Any

from . import _op

HEADER = "x-reproit-op"
_REAL_DATETIME = _dt.datetime
_real_time_ns = time.time_ns


def _ms() -> float | None:
    """The op clock in Unix ms, or None to use the real clock."""
    op = _op.current()
    # logging reads the clock per record, which would shift ticks if log output differs.
    if op is None or sys._getframe(2).f_globals.get("__name__") == "logging":
        return None
    return op.now_ms()


def _time() -> float:
    ms = _ms()
    return _op.real_time() if ms is None else ms / 1000.0


def _time_ns() -> int:
    ms = _ms()
    return _real_time_ns() if ms is None else int(ms * 1_000_000)


class _DateTimeMeta(type):
    """Code that binds `datetime` after install() gets `_DateTime`. The op clock, C drivers,
    and parsers still make real datetimes, so `isinstance` must accept them (python-jose
    relies on it)."""

    def __instancecheck__(cls, obj: object) -> bool:
        return isinstance(obj, _REAL_DATETIME)

    def __subclasscheck__(cls, sub: type) -> bool:
        return issubclass(sub, _REAL_DATETIME)


class _DateTime(_REAL_DATETIME, metaclass=_DateTimeMeta):
    @classmethod
    def now(cls, tz: _dt.tzinfo | None = None) -> Any:
        ms = _ms()
        return super().now(tz) if ms is None else _REAL_DATETIME.fromtimestamp(ms / 1000.0, tz)

    @classmethod
    def utcnow(cls) -> Any:
        return cls.now(_dt.UTC).replace(tzinfo=None)


class _OpRandom(random.Random):
    """The module-level `random` functions route through this, so every derived method follows."""

    def random(self) -> float:
        op = _op.current()
        value = super().random()
        return value if op is None else op.next_rand(value)

    def getrandbits(self, k: int) -> int:
        op = _op.current()
        if op is None or k <= 0:
            return super().getrandbits(k)
        bits = 0
        for remaining in range(k, 0, -32):
            chunk = min(remaining, 32)
            bits = (bits << chunk) | int(op.next_rand(super().random()) * (1 << chunk))
        return bits


def _uuid4() -> uuid.UUID:
    op = _op.current()
    return _op.real_uuid4() if op is None else op.next_uuid()


def _tag_http_connection() -> None:
    # http.client sits under urllib.request, requests, and urllib3.
    orig = http.client.HTTPConnection.putrequest

    def putrequest(self: http.client.HTTPConnection, *args: Any, **kwargs: Any) -> None:
        orig(self, *args, **kwargs)
        if (op := _op.current()) is not None:
            self.putheader(HEADER, op.id)

    http.client.HTTPConnection.putrequest = putrequest  # type: ignore[method-assign]


def _tag_httpx() -> None:
    try:
        import httpx
    except ImportError:
        return

    build = httpx.Client.build_request  # Shared by the sync and async clients.

    def build_request(self: httpx.Client, *args: Any, **kwargs: Any) -> httpx.Request:
        request = build(self, *args, **kwargs)
        if (op := _op.current()) is not None:
            request.headers[HEADER] = op.id
        return request

    httpx.Client.build_request = build_request  # type: ignore[method-assign,assignment]
    httpx.AsyncClient.build_request = build_request  # type: ignore[method-assign,assignment]


def install_hooks() -> None:
    if time.time is _time:
        return
    time.time = _time
    time.time_ns = _time_ns
    _dt.datetime = _DateTime  # type: ignore[misc]
    inst = _OpRandom()
    for name in random.__all__:
        if callable(value := getattr(inst, name, None)) and not isinstance(
            getattr(random, name), type
        ):
            setattr(random, name, value)
    uuid.uuid4 = _uuid4
    _tag_http_connection()
    _tag_httpx()
