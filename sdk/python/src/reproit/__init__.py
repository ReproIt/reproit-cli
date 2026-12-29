"""Repro It shim. Call `install()` before the app imports names such as `from time import time`
(that binds the function at import time), and add `ReproItMiddleware` to an ASGI app
(`ReproItWsgiMiddleware` for WSGI).
With `REPROIT_CONTROL` unset everything here is a passthrough."""

from __future__ import annotations

import contextlib
import importlib
import os
import threading
from typing import TYPE_CHECKING, Any

from ._asgi import ReproItMiddleware
from ._client import Client
from ._job import run_op, run_op_async
from ._jobs import job, job_metadata, replay_jobs, wrap_job
from ._op import (
    AuthReplayError,
    assert_invariant,
    capture_now,
    current,
    env,
    record_value,
    tag_sql,
    unreachable,
    verify_auth,
)
from ._wsgi import ReproItWsgiMiddleware

if TYPE_CHECKING:
    from ._asyncpg import AsyncpgConnection  # noqa: F401
    from ._psycopg import (  # noqa: F401
        PgAsyncConnection,
        PgAsyncCursor,
        PgAsyncServerCursor,
        PgConnection,
        PgCursor,
        PgServerCursor,
    )
    from ._psycopg2 import Psycopg2Connection  # noqa: F401
    from ._redis import instrument_redis  # noqa: F401

_PSYCOPG = (
    "PgAsyncConnection",
    "PgAsyncCursor",
    "PgAsyncServerCursor",
    "PgConnection",
    "PgCursor",
    "PgServerCursor",
)
_LAZY = {**dict.fromkeys(_PSYCOPG, "_psycopg"), "AsyncpgConnection": "_asyncpg"}
_LAZY.update(instrument_redis="_redis", Psycopg2Connection="_psycopg2")
_LAZY.update(wrap_lambda="_lambda", with_lambda="_lambda")
__all__ = [
    "ReproItMiddleware",
    "ReproItWsgiMiddleware",
    "capture_now",
    "current",
    "env",
    "get_client",
    "install",
]
__all__ += ["AuthReplayError", "run_op", "run_op_async", "tag_sql", "verify_auth", *_LAZY]
__all__ += ["assert_invariant", "record_value", "unreachable"]
__all__ += ["job", "job_metadata", "replay_jobs", "wrap_job"]


# Driver package behind each lazy module. A missing one means the extra is not installed.
_DRIVER = {"_psycopg": "psycopg", "_psycopg2": "psycopg2", "_asyncpg": "asyncpg"}


def __getattr__(name: str) -> Any:
    if name not in _LAZY:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    module = _LAZY[name]
    try:
        return getattr(importlib.import_module(f".{module}", __package__), name)
    except ImportError as err:
        driver = _DRIVER.get(module)
        if driver is None or err.name != driver:
            raise
        # AttributeError makes hasattr() return False when the optional driver is missing.
        msg = f"reproit.{name} needs the {driver} package. Install it with: uv add {driver}"
        raise AttributeError(msg) from err


_lock = threading.RLock()  # A signal handler can start a job while its thread is in here.
_client: Client | None = None


def get_client() -> Client | None:
    """The control client, or None when `REPROIT_CONTROL` is unset or malformed."""
    global _client
    if _client is None and (address := os.environ.get("REPROIT_CONTROL")):
        with _lock, contextlib.suppress(ValueError):
            _client = _client or Client(address)
    return _client


def _after_fork_in_child() -> None:
    """The child opens its own connection. A thread that it does not have can hold the lock."""
    global _client, _lock
    _lock = threading.RLock()
    if (parent := _client) is not None:
        _client = None
        parent.abandon()


if hasattr(os, "register_at_fork"):  # Windows has no fork.
    os.register_at_fork(after_in_child=_after_fork_in_child)


def install() -> None:
    """Hook the clock, random, UUID, and outbound HTTP once. No control server means no hooks,
    unless `wrap_lambda` can capture by itself."""
    from ._tape import enabled

    if get_client() is not None or enabled():
        from ._hooks import install_hooks

        install_hooks()
