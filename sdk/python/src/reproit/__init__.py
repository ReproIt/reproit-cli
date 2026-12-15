"""Repro It shim. Call `install()` before the app imports `from datetime import datetime`
(that binds the class at import time), and add `ReproItMiddleware` to an ASGI app.
With `REPROIT_CONTROL` unset everything here is a passthrough."""

from __future__ import annotations

import contextlib
import os
import threading

from ._asgi import ReproItMiddleware
from ._client import Client
from ._op import current, env, tag_sql

__all__ = ["ReproItMiddleware", "current", "env", "get_client", "install", "tag_sql"]

_lock = threading.Lock()
_client: Client | None = None


def get_client() -> Client | None:
    """The control client, or None when `REPROIT_CONTROL` is unset or malformed."""
    global _client
    with _lock:
        if _client is None and (address := os.environ.get("REPROIT_CONTROL")):
            with contextlib.suppress(ValueError):
                _client = Client(address)
        return _client


def install() -> None:
    """Hook the clock, random, UUID, and outbound HTTP once. No control server means no hooks."""
    if get_client() is not None:
        from ._hooks import install_hooks

        install_hooks()
