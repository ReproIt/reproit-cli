"""Stops the wait for an engine that accepts connections and does not answer."""

from __future__ import annotations

import time

COOLDOWN_S = 30.0


class Breaker:
    """Open after a timeout. While open, `admit` refuses, so that a request runs at once without
    Repro It. After the cooldown one caller is admitted as the probe. That moves the end of the
    cooldown on, so the others stay refused, and a probe that never reports only costs one more
    cooldown. It has no lock, because a signal handler or a finalizer can run a job at any time."""

    def __init__(self) -> None:
        self._until = 0.0  # 0 means closed.
        self._probe = [True]  # `pop` gives this to one thread only.

    def admit(self) -> bool:
        if not self._until:
            return True
        if time.monotonic() < self._until:
            return False
        try:
            self._probe.pop()
        except IndexError:
            return False
        # Another probe can have started after the check above.
        first = time.monotonic() >= self._until > 0
        if first:
            self._until = time.monotonic() + COOLDOWN_S
        self._probe.append(True)
        return first or not self._until

    def trip(self) -> None:
        self._until = time.monotonic() + COOLDOWN_S

    def close(self) -> None:
        self._until = 0.0
