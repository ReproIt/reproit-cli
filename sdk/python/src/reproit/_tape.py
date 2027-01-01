"""The op that records a Lambda invocation in process, and how the taps find it."""

from __future__ import annotations

import contextlib
import contextvars
import functools
import importlib.util
import math
import os
import re
import sys
import time
from collections.abc import Callable
from typing import Any

from . import _op

MAX_EFFECTS = 2_000
_KEY = re.compile(r"[0-9a-fA-F]{64}")
WARN_EVERY_S = 60.0
_warned: dict[str, float] = {}  # When each kind of warning was last printed.

# The tapes of the invocations that run now. Lambda runs one for each instance, so a call from a
# thread without the context belongs to it.
active: list[Tape] = []
# Set by the uploader, whose own calls must never be recorded.
muted: contextvars.ContextVar[bool] = contextvars.ContextVar("reproit_muted", default=False)
runner = False  # True under `python -m reproit.lambda_run`.


class Tape(_op.Op):
    """A record mode op that holds its own calls. No proxy strips tags, so it tags nothing."""

    tagging = False

    def __init__(self, trace: str, internal_hosts: frozenset[str]) -> None:
        super().__init__(os.urandom(8).hex(), None, trace)
        self.internal_hosts = internal_hosts
        self.effects: list[dict[str, Any]] = []
        self.support: list[dict[str, Any]] = []
        self.finishers: list[Callable[[], None]] = []
        self.lost = False  # A call that cannot be recorded exactly: no capture is made.

    def lose(self) -> None:
        self.lost = True

    def close(self) -> None:
        """The op ended. A thread or a pooled connection that still has this tape must not keep
        the replies of its calls in memory."""
        self.lose()
        for kept in (self.effects, self.support, self.finishers):
            kept.clear()

    def add(
        self, call: dict[str, Any], reply: dict[str, Any] | None = None, support: bool = False
    ) -> dict[str, Any]:
        """Keep a call. The caller fills `reply` later, and one left empty loses the capture."""
        effect = {"call": call, "reply": reply}
        if self.lost or len(self.effects) + len(self.support) >= MAX_EFFECTS:
            self.lose()
        else:
            (self.support if support else self.effects).append(effect)
        return effect


def warn(kind: str, line: str, every_s: float = WARN_EVERY_S) -> None:
    """Prints one line for each kind of problem in each `every_s`. It must hold no key."""
    now = time.monotonic()
    if now - _warned.get(kind, -every_s) >= every_s:
        _warned[kind] = now
        with contextlib.suppress(Exception):  # Fail open, also when stderr is closed.
            print(f"reproit: {line}", file=sys.stderr)


def current() -> Tape | None:
    """The tape that a call made now belongs to."""
    if muted.get():
        return None
    op = _op.context.get()
    if op is not None:
        return op if isinstance(op, Tape) else None
    if len(active) == 1:
        return active[0]
    for tape in active:  # The owner of this call is unknown.
        tape.lose()
    return None


def lose_current() -> None:
    """A call made now cannot be recorded exactly."""
    if tape := current():
        tape.lose()


@functools.cache
def has_crypto() -> bool:  # Cached: the psycopg tap asks on every query.
    return importlib.util.find_spec("nacl") is not None


def secret(name: str) -> str:
    """A key from the environment. A secret store or a file often adds a final newline."""
    return os.environ.get(name, "").strip()


def warn_key_off() -> None:
    """Says once why in process capture is off, if the capture key is the reason. Under `reproit`
    the SDK needs no key."""
    env = os.environ
    if env.get("REPROIT_CONTROL") or env.get("REPROIT_MODE") == "replay":
        return
    if not _KEY.fullmatch(secret("REPROIT_KEY")):
        line = "capture is OFF: REPROIT_KEY is missing or is not 64 hex characters."
        warn("key", f"{line} Copy it from .reproit/local.key.", math.inf)


def enabled() -> bool:
    """True when this process can capture by itself: no control server, a key, an API key, and
    the crypto package."""
    if os.environ.get("REPROIT_CONTROL") or not secret("REPROIT_API_KEY"):
        return False
    if not _KEY.fullmatch(secret("REPROIT_KEY")):
        return False
    return has_crypto()
