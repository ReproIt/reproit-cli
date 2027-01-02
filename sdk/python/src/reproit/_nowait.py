"""When a handler can run before the reply to its `start`. See docs/protocol.md, "Handlers that do
not wait". Each control connection has one `Permit`."""

from __future__ import annotations

import time
from typing import Any

LEASE_S = 1.0  # After this long without a reply that allows it, a handler waits again.
# Bound at import, so that no fake clock of the app or of a replay moves the lease.
_monotonic = time.monotonic


class Permit:
    """The permission of one connection, and the starts that still have no reply. It has no lock,
    because each shared step is one call that is atomic across threads."""

    def __init__(self) -> None:
        self._allowed_at: float | None = None  # None until the engine allowed it once.
        self._taken_back = False
        self._waited: set[int] = set()
        self._unwaited: dict[int, float] = {}  # Frame ID to deadline, the oldest first.

    def stamp(self, msg: dict[str, Any]) -> dict[str, Any]:
        """`msg` as it goes out. Only a `start` after the first permission has `no_wait`."""
        if msg.get("t") != "start" or self._allowed_at is None:
            return msg
        return {**msg, "no_wait": not self._taken_back}

    def sent(self, frame_id: int, line: bytes, deadline: float) -> bool:
        """Note a frame before it goes out. True means that nobody waits for its reply."""
        # A `start` that did not fit in a frame went out as a `skip`, which always waits.
        if not line.startswith(b'{"id":%d,"t":"start",' % frame_id):
            return False
        at = self._allowed_at
        if not self._taken_back and at is not None and _monotonic() - at <= LEASE_S:
            self._unwaited[frame_id] = deadline
            return True
        self._waited.add(frame_id)
        return False

    def read(self, reply: dict[str, Any]) -> float | None:
        """Apply a reply, in the order of the connection. Returns the deadline when it answers a
        `start` that nobody waits for."""
        frame_id = reply["id"]
        deadline = self._unwaited.pop(frame_id, None)
        if deadline is None:
            if frame_id not in self._waited:
                return None
            self._waited.discard(frame_id)
        if reply.get("t") == "ok":  # An `error` reply does not change the state.
            if reply.get("no_wait") is True:
                self._allowed_at = _monotonic()
            elif self._allowed_at is not None:
                self._taken_back = True
        return deadline

    def forget(self, frame_id: int) -> None:
        """Drop a waited `start` whose reply is overdue."""
        self._waited.discard(frame_id)

    def late(self) -> bool:
        """True when the oldest unwaited `start` is past its deadline."""
        try:
            deadline = next(iter(self._unwaited.values()), None)
        except RuntimeError:  # Another thread changed the table. The next call looks again.
            return False
        return deadline is not None and deadline <= _monotonic()

    def expire(self) -> bool:
        """Drop each unwaited `start` past its deadline. True when there was one."""
        found = False
        while self.late():
            try:
                frame_id = next(iter(self._unwaited))
            except (StopIteration, RuntimeError):
                break
            found |= self._unwaited.pop(frame_id, None) is not None
        return found
