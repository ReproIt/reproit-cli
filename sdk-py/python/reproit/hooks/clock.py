"""Clock and timers. Replaces `time.time`, `time.monotonic`, `time.perf_counter`
and their `_ns` forms, `datetime.datetime.now` and `utcnow` (through the
engine, see `src/clock.rs`), `asyncio.sleep`, and `time.sleep`. `date.today`
and `datetime.today` read the hooked `time.time`.

In replay the clock returns the recorded time, and a timer that fired when
recorded fires at once, in recorded order. A timer with no recording never
fires. The event loop reads its own clock, which is not the app's: asyncio
keeps the real `time.monotonic`.
"""

from __future__ import annotations

import asyncio
import asyncio.base_events
import datetime as _dt
import sys
import time as _time
import types
import warnings

from .. import _mode, hook

REAL = types.SimpleNamespace(
    time_ns=_time.time_ns,
    monotonic_ns=_time.monotonic_ns,
    perf_counter_ns=_time.perf_counter_ns,
    monotonic=_time.monotonic,
    sleep=_time.sleep,
    asyncio_sleep=asyncio.sleep,
)


def _read(source: str, live_ns) -> int:
    if _mode.outside_operation_in_replay() or hook.passthrough():
        return live_ns()

    def live():
        value = live_ns()
        return value, value

    return hook.effect_sync(lambda: {"kind": "clock", "call": {"source": source}}, live, int)


def time_ns() -> int:
    return _read("wall", REAL.time_ns)


def time() -> float:
    return time_ns() / 1e9


def monotonic_ns() -> int:
    return _read("monotonic", REAL.monotonic_ns)


def monotonic() -> float:
    return monotonic_ns() / 1e9


def perf_counter_ns() -> int:
    return _read("monotonic", REAL.perf_counter_ns)


def perf_counter() -> float:
    return perf_counter_ns() / 1e9


def _now(cls, tz=None):
    """`datetime.now`, as the pure Python `datetime` computes it, from the
    hooked wall clock. The C method entry calls it (`src/clock.rs`)."""
    if tz is not None and not isinstance(tz, _dt.tzinfo):
        raise TypeError("tzinfo argument must be None or of a tzinfo subclass")
    seconds, rest = divmod(time_ns(), 1_000_000_000)
    return cls.fromtimestamp(seconds, tz).replace(microsecond=rest // 1000)


def _utcnow(cls):
    if sys.version_info >= (3, 12):
        warnings.warn(
            "datetime.datetime.utcnow() is deprecated and scheduled for removal in a future "
            "version. Use timezone-aware objects to represent datetimes in UTC: "
            "datetime.datetime.now(datetime.UTC).",
            DeprecationWarning,
            stacklevel=2,
        )
    seconds, rest = divmod(time_ns(), 1_000_000_000)
    at = cls.fromtimestamp(seconds, _dt.timezone.utc)
    return at.replace(microsecond=rest // 1000, tzinfo=None)


def _timer(delay_s: float) -> dict:
    return {"kind": "timer", "call": {"delay_ms": max(0, int(delay_s * 1000))}}


async def sleep(delay: float, result=None):
    """A timer. `sleep(0)` only yields to other tasks, so it is no timer."""
    if delay <= 0 or hook.passthrough() or _mode.outside_operation_in_replay():
        return await REAL.asyncio_sleep(delay, result)

    async def live():
        await REAL.asyncio_sleep(delay)
        return {"fired": True}, result

    try:
        return await hook.effect(lambda: _timer(delay), live, lambda _: result)
    except hook.Diverged:
        # A timer with no recording never fires (see "Replay" in the design).
        await asyncio.get_running_loop().create_future()


def sleep_sync(delay: float) -> None:
    """`time.sleep` in a worker thread. In replay it returns at once."""
    if delay <= 0 or hook.passthrough() or _mode.outside_operation_in_replay():
        return REAL.sleep(delay)

    def live():
        REAL.sleep(delay)
        return {"fired": True}, None

    return hook.effect_sync(lambda: _timer(delay), live, lambda _: None)


def install() -> None:
    # The event loop computes its deadlines from its own clock: a copy of the
    # real `time` module.
    real = {name: getattr(_time, name) for name in dir(_time) if not name.startswith("_")}
    asyncio.base_events.time = types.SimpleNamespace(**real)
    for name, value in {
        "time": time,
        "time_ns": time_ns,
        "monotonic": monotonic,
        "monotonic_ns": monotonic_ns,
        "perf_counter": perf_counter,
        "perf_counter_ns": perf_counter_ns,
        "sleep": sleep_sync,
    }.items():
        setattr(_time, name, value)
    # `date.today` and `datetime.today` read `time.time`.
    try:
        _mode.engine().hook_datetime(_now, _utcnow)
    except RuntimeError as error:
        # A runtime with another method layout: datetime.now stays live.
        reason = f"datetime.now is not hooked: {error}"
        print(f"reproit: {reason}", file=sys.stderr)
        _mode.drifted(reason)
    asyncio.sleep = sleep
    asyncio.tasks.sleep = sleep
