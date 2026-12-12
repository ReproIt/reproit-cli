"""The hook point: the one shape of every hook, for the SDK's own hooks and
for each driver adapter in `reproit.drivers`.

A hook gives three parts, and the SDK does the rest:

- `call`: the call in the record format, `{"kind": ..., "call": {...}}`. It
  is the match key in replay, so it must not hold values that change
  between runs (a connection ID, a timestamp of the driver).
- `live`: runs the real library call and returns `(recorded, value)`. The
  SDK stores `recorded`, a JSON value, and the app gets `value`.
- `from_recorded`: makes the app value again from `recorded` in replay.

`error_of` turns a raised error into JSON for the capture, and
`error_from` turns that JSON back into the error that the library raises.
The SDK journals the call, keeps it pending while it waits (decision 240),
asks the CLI in replay, releases the result in the recorded order, and runs
a database or cache call live in seeded replay. An adapter has no matching,
redaction, journal, or upload code.

    async def fetch(self, query, *args):
        return await hook.effect(
            lambda: {"kind": "database", "call": {"sql": query, "params": list(args)}},
            lambda: _rows(real_fetch(self, query, *args)),
            _records_from,
            error_of=_pg_error_json,
            error_from=_pg_error,
        )
"""

from __future__ import annotations

import asyncio
import contextlib
import json
from collections.abc import Awaitable, Callable, Iterator
from typing import Any, TypeVar

from . import _mode, _order, _seeded

T = TypeVar("T")
Recorded = tuple[Any, T]

# Calls that can wait: a crash before the result leaves one pending (decision 240).
WAITS = ("database", "http", "cache", "timer")


class HookError(Exception):
    """A call failed in replay, with the recorded error, and the hook gave no
    `error_from` that makes the library's own error."""

    def __init__(self, recorded: Any) -> None:
        super().__init__(recorded if isinstance(recorded, str) else json.dumps(recorded))
        self.recorded = recorded


class Diverged(Exception):  # noqa: N818 - the name of the replay verdict
    """Replay has no recording for a call. The CLI has recorded the divergence."""

    def __init__(self, reason: str) -> None:
        super().__init__(f"reproit replay diverged: {reason}")


def error_json(error: BaseException) -> Any:
    """The JSON form of a raised error, enough to make it again in replay."""
    return {"name": type(error).__name__, "message": str(error)}


def error_from_json(recorded: Any) -> BaseException:
    return HookError(recorded)


def _dumps(value: Any) -> str:
    return json.dumps(value, separators=(",", ":"))


@contextlib.contextmanager
def driver_work() -> Iterator[None]:
    """Runs a library's own work (a pool that opens a connection, a client
    handshake) with every hook live and unrecorded. When and how often it
    runs is not the app's doing (decision 251). Tasks made inside inherit it."""
    token = _mode.set_quiet(True)
    try:
        yield
    finally:
        _mode.reset_quiet(token)


def _path() -> tuple[str, _mode.Operation | None]:
    if _mode.quiet():
        return "live", None
    operation = _mode.current()
    current_mode = _mode.mode()
    if current_mode == "replay":
        return "replay", operation
    if current_mode == "record" and operation is not None and operation.sampled:
        return "record", operation
    return "live", None


def passthrough() -> bool:
    """True when hooks call the real system and do nothing else. A hook can
    check it first, so such a call pays almost nothing."""
    return _path()[0] == "live"


def lookup(operation: _mode.Operation | None, text: str) -> tuple[int, dict]:
    """The recorded position and result of a call. Raises Diverged."""
    if operation is None:
        summary = _mode.engine().call_summary(text)
        raise Diverged(f"{summary} outside any operation")
    try:
        position, result = _mode.engine().replay_effect(operation.id, operation.next_seq(), text)
    except _mode.engine().Diverged as error:
        raise Diverged(str(error)) from None
    return position, json.loads(result)


def _record(operation: _mode.Operation, text: str, result: dict) -> None:
    _mode.guarded(lambda: _mode.engine().effect(operation.id, text, _dumps(result)))


def _pending(operation: _mode.Operation, call: dict, text: str) -> int | None:
    if call["kind"] not in WAITS:
        return None
    return _mode.guarded(lambda: _mode.engine().pending(operation.id, text))


def _settled(ticket: int | None, answered: bool) -> None:
    if ticket is not None:
        _mode.guarded(lambda: _mode.engine().settled(ticket, answered))


async def _never() -> Any:
    await asyncio.get_running_loop().create_future()


async def effect(
    call: Callable[[], dict],
    live: Callable[[], Awaitable[Recorded]],
    from_recorded: Callable[[Any], T],
    error_of: Callable[[BaseException], Any] = error_json,
    error_from: Callable[[Any], BaseException] = error_from_json,
    while_pending: Callable[[], Awaitable[T]] | None = None,
) -> T:
    """A call that waits on the event loop. `while_pending` runs in replay
    for a call that had no end at the crash, so it never answers. A driver
    can end it as the library would, with its own timeout."""
    path, operation = _path()
    if path == "live":
        return (await live())[1]
    built = call()
    text = _dumps(built)
    if path == "replay":
        return await _replay(
            operation,
            built,
            text,
            live,
            from_recorded,
            error_of,
            error_from,
            while_pending or _never,
        )
    ticket = _pending(operation, built, text)
    token = _mode.set_quiet(True)
    try:
        recorded, value = await live()
    except asyncio.CancelledError:
        # The app dropped the call: it ended with no result (decision 283).
        _settled(ticket, False)
        raise
    except Exception as error:
        _settled(ticket, True)
        _record(operation, text, {"error": _mode.guarded(lambda e=error: error_of(e))})
        raise
    finally:
        _mode.reset_quiet(token)
    _settled(ticket, True)
    _record(operation, text, {"ok": recorded})
    return value


async def _replay(operation, built, text, live, from_recorded, error_of, error_from, pending):
    if _seeded.runs_live(operation, built, text):
        return await _seeded.run(operation, built, text, live, error_of, pending)
    position, result = lookup(operation, text)
    if result.get("pending") is True:
        return await pending()
    await _order.completion(position)
    if "ok" in result:
        return from_recorded(result["ok"])
    raise error_from(result.get("error"))


def effect_sync(
    call: Callable[[], dict],
    live: Callable[[], Recorded],
    from_recorded: Callable[[Any], T],
    error_of: Callable[[BaseException], Any] = error_json,
    error_from: Callable[[Any], BaseException] = error_from_json,
) -> T:
    """`effect` for a call that does not wait on the event loop: the clock,
    randomness, the environment, and a sync driver in a worker thread."""
    path, operation = _path()
    if path == "live":
        return live()[1]
    built = call()
    text = _dumps(built)
    if path == "replay":
        if _seeded.runs_live(operation, built, text):
            return _seeded.run_sync(operation, built, text, live, error_of)
        _, result = lookup(operation, text)
        if result.get("pending") is True:
            raise Diverged(f"{_mode.engine().call_summary(text)}: pending at the crash")
        if "ok" in result:
            return from_recorded(result["ok"])
        raise error_from(result.get("error"))
    ticket = _pending(operation, built, text)
    token = _mode.set_quiet(True)
    try:
        recorded, value = live()
    except Exception as error:
        _settled(ticket, True)
        _record(operation, text, {"error": _mode.guarded(lambda e=error: error_of(e))})
        raise
    finally:
        _mode.reset_quiet(token)
    _settled(ticket, True)
    _record(operation, text, {"ok": recorded})
    return value


def mark_incomplete(reason: str) -> None:
    """Marks the current operation as one that replay cannot reproduce in
    full, for a library call that the hook cannot record."""
    operation = _mode.current()
    if _mode.mode() == "record" and operation is not None and operation.sampled:
        _mode.guarded(lambda: _mode.engine().mark_incomplete(operation.id, reason))


def capture_body(body: bytes, content_type: str | None) -> Any:
    """A body in the record format, for a call that sends or gets one."""
    return json.loads(_mode.engine().capture_body(body, content_type))


def body_bytes(body: Any) -> bytes | None:
    """The bytes of a recorded body, or None when only its digest is stored."""
    return _mode.engine().body_bytes(_dumps(body))


# Seeded replay, for a driver with a seed part.
seeded_store = _seeded.store
seeded_address = _seeded.address
seeded_database = _seeded.database


def seeded_value(value: Any) -> Any:
    """A SQL value as the seeded server takes it: a mask in a typed column
    becomes its stand-in (decision 325). Other values stay."""
    if _seeded.TARGETS is None or _seeded.TARGETS.sql_system is None or not isinstance(value, str):
        return value
    return _mode.engine().seeded_stand_in(value) or value
