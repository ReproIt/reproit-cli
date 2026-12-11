"""Replay of the completion order on one asyncio event loop.

A recorded operation stores its calls in the order they completed. In
replay each hooked call gets its recorded result at once, so without a rule
the calls of `asyncio.gather` would complete in the order the app made them.
The replay loop holds each recorded completion and releases the held ones
one at a time, lowest recorded position first, only when the loop has no
other ready work. So a call waits for every call in flight that completed
before it in production, and the code after each await runs in the recorded
order.

The rule needs the loop to tell when it is idle. `ReplayLoop` is the event
loop of the replay runner, a `SelectorEventLoop` that checks before each
iteration. A loop of another kind (uvloop, a loop of the app's own) releases
each completion at once.
"""

from __future__ import annotations

import asyncio
import contextlib
import heapq
import itertools
from collections.abc import Iterator


def _holds() -> bool:
    """The hook that `ReplayLoop` uses is not public in asyncio. A Python
    without it replays with no held completions, which keeps call order, not
    recorded order. `_ready` is an attribute of each loop, so the check needs
    a loop."""
    loop = asyncio.SelectorEventLoop()
    try:
        return hasattr(loop, "_run_once") and hasattr(loop, "_ready")
    finally:
        loop.close()


class ReplayLoop(asyncio.SelectorEventLoop):
    """Releases held completions in recorded order when the loop is idle."""

    def __init__(self) -> None:
        super().__init__()
        self._held: list[tuple[int, int, asyncio.Future]] = []
        self._arrival = itertools.count()
        self.busy = 0

    def hold(self, position: int) -> asyncio.Future:
        future = self.create_future()
        heapq.heappush(self._held, (position, next(self._arrival), future))
        return future

    def _run_once(self) -> None:
        # Idle: nothing is ready, so no call in flight can still ask for an
        # earlier result. One completion goes, and its continuation runs first.
        while self._held and not self._ready and not self.busy:
            _, _, future = heapq.heappop(self._held)
            if not future.done():
                future.set_result(None)
                break
        super()._run_once()


async def completion(position: int) -> None:
    """Waits until the recorded completion at `position` is due."""
    loop = asyncio.get_running_loop()
    if isinstance(loop, ReplayLoop):
        await loop.hold(position)


@contextlib.contextmanager
def busy() -> Iterator[None]:
    """Releases no completion while a call that replay already answered
    still waits on its own I/O: a driver that gives the recorded result
    through a server in the app. Without it the loop is idle during that
    I/O, and a later completion would go first."""
    loop = asyncio.get_running_loop()
    if not isinstance(loop, ReplayLoop):
        yield
        return
    loop.busy += 1
    try:
        yield
    finally:
        loop.busy -= 1


def new_loop() -> asyncio.AbstractEventLoop:
    return ReplayLoop() if _holds() else asyncio.SelectorEventLoop()
