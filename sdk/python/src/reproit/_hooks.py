"""Process-wide hooks: clock, random, secrets, UUID, and the outbound op header."""

from __future__ import annotations

import base64
import datetime as _dt
import gc
import http.client
import os
import random
import secrets
import sys
import time
import urllib.parse
import uuid
from collections.abc import Sequence
from types import FrameType
from typing import Any

from . import _op, _route

HEADER = "x-reproit-op"
_real_time_ns = time.time_ns
# Loggers and DB drivers and pools keep the real clock and the real random bytes. How often they
# read can differ between record and replay, which would shift every later value of the app.
_DRIVERS = (
    "logging",
    "sqlalchemy.pool",
    "sqlalchemy.dialects",
    "asyncpg",
    "psycopg",
    "psycopg_pool",
    "pymysql",
    "pymongo",
    "redis",
)
_DRIVER_PREFIXES = tuple(f"{name}." for name in _DRIVERS)


def _is_driver(module: object) -> bool:
    return isinstance(module, str) and (module in _DRIVERS or module.startswith(_DRIVER_PREFIXES))


def _caller() -> FrameType | None:
    """The frame that called the hooked function, or None when C code called it directly."""
    try:
        return sys._getframe(3)
    except ValueError:
        return None


def _ms() -> float | None:
    """The op clock in Unix ms, or None to use the real clock."""
    if (op := _op.current()) is None or (frame := _caller()) is None:
        return None
    module = frame.f_globals.get("__name__")
    # `logging` itself was never recorded. Old captures hold the reads of all other callers.
    if module == "logging" or (not op.old_clock and _is_driver(module)):
        return None
    return op.now_ms()


class _Clock:
    """`time.time` and `time.time_ns` as bound methods. A plain function binds `self` when a class
    keeps it as an attribute, as DRF does with `timer = time.time`. The builtins do not bind."""

    def time(self) -> float:
        ms = _ms()
        return _op.real_time() if ms is None else ms / 1000.0

    def time_ns(self) -> int:
        ms = _ms()
        return _real_time_ns() if ms is None else int(ms * 1_000_000)


_clock = _Clock()
_time, _time_ns = _clock.time, _clock.time_ns


def _patch_datetime() -> None:
    """Replace `now` and `utcnow` on the real `datetime` class, which stays in place. A Python
    subclass in its place crashes C extensions such as pandas that subclass it: their traverse slot
    and the one of the subclass call each other until the stack overflows. A subclass with its own
    metaclass also breaks classes such as `pydantic_extra_types.pendulum_dt.DateTime`."""
    import ctypes  # Some small Python builds have none.

    cls, modified = _dt.datetime, ctypes.pythonapi.PyType_Modified
    # The class is immutable to `setattr`. This is the dict behind its read-only `__dict__`.
    namespace: dict[str, Any] = gc.get_referents(cls.__dict__)[0]
    real_now, real_utcnow = namespace["now"], namespace["utcnow"]

    def now(kind: type[_dt.datetime], tz: _dt.tzinfo | None = None) -> _dt.datetime:
        if (ms := _ms()) is None:
            return real_now.__get__(None, kind)(tz)  # type: ignore[no-any-return]
        return kind.fromtimestamp(ms / 1000.0, tz)

    def utcnow(kind: type[_dt.datetime]) -> _dt.datetime:
        if (ms := _ms()) is None:
            return real_utcnow.__get__(None, kind)()  # type: ignore[no-any-return]
        return kind.fromtimestamp(ms / 1000.0, _dt.UTC).replace(tzinfo=None)

    for function in (now, utcnow):
        function.__qualname__ = f"datetime.{function.__name__}"
        namespace[function.__name__] = classmethod(function)
    modified(ctypes.py_object(cls))  # Drops the cached lookups.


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


def _is_loop_callback() -> bool:
    """True in a callback of an event loop, outside every task."""
    aio = sys.modules.get("asyncio")
    if aio is None or (loop := aio._get_running_loop()) is None:
        return False
    return aio.current_task(loop) is None


class _TapeRandom(random.SystemRandom):
    """In an op, takes its bytes from the random bytes tape."""

    def randbytes(self, n: int) -> bytes:
        op = _op.current()
        if op is None or not (isinstance(n, int) and 0 < n <= _op.MAX_RANDOM_BYTES):
            return super().randbytes(n)
        return op.random_bytes(n, super().randbytes)

    def getrandbits(self, k: int) -> int:
        if not (isinstance(k, int) and 0 < k <= 8 * _op.MAX_RANDOM_BYTES):
            return super().getrandbits(k)
        size = (k + 7) // 8
        return int.from_bytes(self.randbytes(size)) >> (size * 8 - k)


_real_secrets = secrets._sysrand  # type: ignore[attr-defined]
_tape_secrets = _TapeRandom()


def _secrets_source(function: str) -> random.SystemRandom:
    """The source for one call of `secrets.<function>`. asyncpg makes its SCRAM nonce in Cython,
    which has no Python frame: the caller seen here is then whatever runs the event loop. So the
    tape is only for a caller whose code names the function. A miss is safe: real bytes and no
    tape, in record and in replay."""
    if _op.current() is None or (frame := _caller()) is None:
        return _real_secrets  # type: ignore[no-any-return]
    code = frame.f_code
    named = any(function in names for names in (code.co_names, code.co_varnames, code.co_freevars))
    # The code that drives a loop can name the function too, so a loop callback is never taped.
    if not named or _is_driver(frame.f_globals.get("__name__")) or _is_loop_callback():
        return _real_secrets  # type: ignore[no-any-return]
    return _tape_secrets


class _Secrets:
    """The functions of `secrets`, as bound methods for the reason that `_Clock` gives. They do
    not call each other, so that each one sees the caller of the app."""

    def token_bytes(self, nbytes: int | None = None) -> bytes:
        source = _secrets_source("token_bytes")
        return source.randbytes(secrets.DEFAULT_ENTROPY if nbytes is None else nbytes)

    def token_hex(self, nbytes: int | None = None) -> str:
        source = _secrets_source("token_hex")
        return source.randbytes(secrets.DEFAULT_ENTROPY if nbytes is None else nbytes).hex()

    def token_urlsafe(self, nbytes: int | None = None) -> str:
        source = _secrets_source("token_urlsafe")
        token = source.randbytes(secrets.DEFAULT_ENTROPY if nbytes is None else nbytes)
        return base64.urlsafe_b64encode(token).rstrip(b"=").decode("ascii")

    def randbelow(self, exclusive_upper_bound: int) -> int:
        source = _secrets_source("randbelow")
        if exclusive_upper_bound <= 0:
            raise ValueError("Upper bound must be positive.")
        return source._randbelow(exclusive_upper_bound)  # type: ignore[attr-defined,no-any-return]

    def choice[T](self, seq: Sequence[T]) -> T:
        return _secrets_source("choice").choice(seq)

    def randbits(self, k: int) -> int:
        return _secrets_source("randbits").getrandbits(k)


def _patch_secrets() -> None:
    taped = _Secrets()
    for name in ("token_bytes", "token_hex", "token_urlsafe", "randbelow", "choice", "randbits"):
        setattr(secrets, name, getattr(taped, name))


def _uuid7() -> uuid.UUID:
    real = _op.real_uuid7
    assert real is not None  # Installed only where `uuid.uuid7` exists.
    op = _op.current()
    return real() if op is None else op.next_uuid7(real)


def _uuid4() -> uuid.UUID:
    op = _op.current()
    return _op.real_uuid4() if op is None else op.next_uuid()


def _headers(scheme: str, host: str, port: int | None) -> list[tuple[str, str]]:
    if (op := _op.current()) is None:
        return []
    # Trace headers go only to REPROIT_INTERNAL_HOSTS. An entry without a port matches any port.
    hosts = {h.strip() for h in os.environ.get("REPROIT_INTERNAL_HOSTS", "").lower().split(",")}
    own = [(HEADER, op.id)] if op.tagging else []  # No proxy would strip it.
    hosts |= getattr(op, "internal_hosts", set())
    host = (f"[{host}]" if ":" in host else host).lower()  # Entries write IPv6 in brackets.
    if host not in hosts and f"{host}:{port or (443 if scheme == 'https' else 80)}" not in hosts:
        return own
    return [*own, (_op.TRACE_HEADER, op.trace), (_op.PARENT_HEADER, op.id)]


def _tag_http_connection() -> None:
    # http.client sits under urllib.request, requests, and urllib3.
    orig = http.client.HTTPConnection.putrequest

    def putrequest(
        self: http.client.HTTPConnection, method: str, url: str, *args: Any, **kwargs: Any
    ) -> None:
        if (op := _op.current()) is not None:
            _route.check_route(op, self.host, self.port)
        orig(self, method, url, *args, **kwargs)
        # Through a proxy the target is the absolute URL or the CONNECT tunnel, not self.host.
        tunnel = getattr(self, "_tunnel_host", None)
        where = (tunnel, getattr(self, "_tunnel_port", None)) if tunnel else (self.host, self.port)
        scheme = ""
        try:
            target = urllib.parse.urlsplit(url)
            if target.hostname:
                where = (target.hostname, target.port)
            scheme = target.scheme
        except ValueError:  # `http.client` sends targets that are no valid URL.
            pass
        for name, value in _headers(scheme, *where):
            self.putheader(name, value)

    http.client.HTTPConnection.putrequest = putrequest  # type: ignore[method-assign]


def _tag_httpx() -> None:
    try:
        import httpx
    except ImportError:
        return

    build = httpx.Client.build_request  # Shared by the sync and async clients.

    def build_request(self: httpx.Client, *args: Any, **kwargs: Any) -> httpx.Request:
        request = build(self, *args, **kwargs)
        for name, value in _headers(request.url.scheme, request.url.host, request.url.port):
            request.headers[name] = value
        return request

    httpx.Client.build_request = build_request  # type: ignore[method-assign,assignment]
    httpx.AsyncClient.build_request = build_request  # type: ignore[method-assign,assignment]


def install_hooks() -> None:
    if time.time is _time:
        return
    time.time = _time
    time.time_ns = _time_ns
    try:
        _patch_datetime()
    except (ImportError, AttributeError, IndexError, KeyError, TypeError) as err:
        # Another interpreter can keep its types in another way. The app must still start.
        print(f"reproit: datetime.now() keeps the real clock: {err!r}", file=sys.stderr)
    inst = _OpRandom()
    for name in random.__all__:
        if callable(value := getattr(inst, name, None)) and not isinstance(
            getattr(random, name), type
        ):
            setattr(random, name, value)
    if hasattr(os, "register_at_fork"):  # Windows has no fork.
        # CPython does this for its own instance. Else each child gives the same sequence.
        os.register_at_fork(after_in_child=inst.seed)
    uuid.uuid4 = _uuid4
    if sys.version_info >= (3, 14):
        uuid.uuid7 = _uuid7
    _patch_secrets()  # `SystemRandom` keeps no state, so a forked child needs no reseed.
    _tag_http_connection()
    _tag_httpx()
    _route.route_urllib3()
