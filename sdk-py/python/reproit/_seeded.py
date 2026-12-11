"""Seeded replay (see "Seeded replay" in the design). A database or cache call
runs live against a temporary server that holds the recorded state, and the
CLI gets the call and its result. The CLI starts only the stores that the
capture used, and a driver reaches each one through its bridge in this
process (decision 338).
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import threading
from dataclasses import dataclass

from . import _mode

STORES = ("postgres", "mysql", "redis", "mongodb")


@dataclass(frozen=True)
class Seeded:
    """The stores of a seeded replay: the SQL system and its database, and
    whether Redis and MongoDB run."""

    sql_system: str | None
    database: str | None
    redis: bool
    mongodb: bool


def from_env(env=os.environ) -> Seeded | None:
    """The seeded stores, or None. A partial or double SQL part is a CLI
    fault: nothing is seeded, and every call comes from the recording."""
    stores = [store for store in env.get("REPROIT_SEEDED_STORES", "").split(",") if store]
    database = env.get("REPROIT_SEEDED_DATABASE") or None
    if any(store not in STORES for store in stores):
        return None
    sql = [store for store in stores if store in ("postgres", "mysql")]
    if len(sql) > 1 or (len(sql) == 1) != (database is not None):
        return None
    seeded = Seeded(sql[0] if sql else None, database, "redis" in stores, "mongodb" in stores)
    return seeded if sql or seeded.redis or seeded.mongodb else None


# Read once at start: in replay the env hook answers later reads from the recording.
TARGETS: Seeded | None = None


def load() -> None:
    global TARGETS
    TARGETS = from_env() if _mode.mode() == "replay" else None


def store(name: str) -> bool:
    """True in seeded replay when the CLI runs the store `name`."""
    if TARGETS is None:
        return False
    if name in ("postgres", "mysql"):
        return TARGETS.sql_system == name
    return getattr(TARGETS, name, False) is True


def database() -> str | None:
    """The database of the seeded SQL server, which the app must use."""
    return TARGETS.database if TARGETS is not None else None


def address(name: str) -> str:
    """Where a driver of store `name` connects: a socket path on Linux and
    macOS, `127.0.0.1:<port>` on Windows. It raises when the bridge cannot
    start, so the driver fails to connect, as with a server that is down."""
    return _mode.engine().seeded_address(name, _mode.SDK_VERSION)


def served(call: dict) -> bool:
    """True when the seeded stores serve this call. A call of a store that
    the CLI did not start comes from the recording."""
    body = call["call"]
    system = body.get("system", "postgres") if call["kind"] == "database" else None
    if call["kind"] == "cache":
        return store("redis")
    return system is None or store(system)


def runs_live(operation: _mode.Operation | None, call: dict, text: str) -> bool:
    """True when this call runs against a seeded server in this replay."""
    if TARGETS is None or not served(call):
        return False
    engine = _mode.engine()
    # An answered read with a computed column comes from the capture (decision 314).
    if operation is not None and engine.serves_answer(operation.id, text):
        return False
    return engine.runs_seeded(text)


def holds(operation: _mode.Operation | None, text: str) -> bool:
    """A statement of the target with no end in the recording: it waits for
    its deadline, not for the server (decision 303)."""
    return operation is not None and _mode.engine().holds_statement(operation.id, text)


async def run(operation, call: dict, text: str, live, error_of, while_pending):
    """Runs a call live against the seeded servers in its recorded turn and
    reports it. A report that fails ends the call: replay fails closed."""
    engine = _mode.engine()
    if operation is None:
        return (await live())[1]
    seq = operation.next_seq()
    if engine.is_ordered(text):
        await waited("reproit-seeded-turn", engine.seeded_turn, operation.id)
    if holds(operation, text):
        return await while_pending()
    token = _mode.set_quiet(True)
    try:
        recorded, value = await live()
    except Exception as error:
        report(operation, seq, text, {"error": error_of(error)})
        raise
    finally:
        _mode.reset_quiet(token)
    report(operation, seq, text, {"ok": recorded})
    return value


def run_sync(operation, call: dict, text: str, live, error_of):
    """`run` for a driver that does not wait on the event loop."""
    engine = _mode.engine()
    if operation is None:
        return live()[1]
    seq = operation.next_seq()
    if engine.is_ordered(text):
        engine.seeded_turn(operation.id)
    token = _mode.set_quiet(True)
    try:
        recorded, value = live()
    except Exception as error:
        report(operation, seq, text, {"error": error_of(error)})
        raise
    finally:
        _mode.reset_quiet(token)
    report(operation, seq, text, {"ok": recorded})
    return value


async def waited(name: str, blocking, *args):
    """The result of a blocking engine wait, which runs on its own thread.
    The default executor of asyncio has at most 32 threads, and the wait for
    the next operation holds one for the whole replay. Turns that wait there
    for a later operation could use up the pool and stall replay. As with the
    Node.js SDK, there is one thread for each operation that waits."""
    loop = asyncio.get_running_loop()
    future = loop.create_future()

    def settle(value, error) -> None:
        if future.done():
            return
        if error is not None:
            future.set_exception(error)
        else:
            future.set_result(value)

    def wait() -> None:
        try:
            value, error = blocking(*args), None
        except Exception as raised:  # noqa: BLE001 - the waiting task raises it
            value, error = None, raised
        # The loop is closed when the app ends first: nothing waits then.
        with contextlib.suppress(RuntimeError):
            loop.call_soon_threadsafe(settle, value, error)

    threading.Thread(target=wait, name=name, daemon=True).start()
    return await future


def report(operation, seq: int, text: str, result: dict) -> None:
    _mode.engine().seeded(operation.id, seq, text, json.dumps(result, separators=(",", ":")))
