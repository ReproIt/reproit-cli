"""The mode and the operation context.

The mode is chosen once, at start, from REPROIT_MODE:

- record (the default): hooks call the real system and the engine records
  each call. An SDK fault never reaches the app: the capture is dropped.
- replay: hooks never call a real system. Each call gets its recorded
  result from the CLI. A call with no recording stops the replay.
- off: hooks call the real system and nothing else happens.

An operation is one unit of work with its own capture: the startup, or one
inbound request. A context variable holds the current operation, so each
asyncio task and each thread that copies the context (FastAPI runs a sync
route in a worker thread that does) belongs to the operation that made it.
"""

from __future__ import annotations

import contextvars
import itertools
import json
import os
import sys
import threading
from dataclasses import dataclass, field
from typing import Any

try:
    from . import _engine
except ImportError as error:  # No wheel for this platform: the SDK stays off.
    _engine = None
    ENGINE_ERROR: str | None = (
        f"the Repro It engine for this platform does not load ({error}). "
        "Install the reproit-sdk wheel for this platform"
    )
else:
    ENGINE_ERROR = None

SDK_VERSION = "0.1.0"
# Longer text is cut: an error message, and a function name in a group key.
MESSAGE_CHARS = 1000
FUNCTION_CHARS = 200

SDK_ROOT = os.path.dirname(os.path.abspath(__file__)) + os.sep


@dataclass(eq=False)
class Operation:
    """The state of one running operation."""

    id: str
    name: str
    sampled: bool = True
    parent: str | None = None
    # Replay: the position of each lookup. Thread safe in CPython.
    seq: itertools.count = field(default_factory=itertools.count)
    failure: dict | None = None
    # The first error-level log from app code in this operation.
    logged: dict | None = None
    handled: bool = False
    # Replay: the outcome that the middleware saw, as `end` takes it.
    outcome: tuple | None = None

    def next_seq(self) -> int:
        return next(self.seq)


_current: contextvars.ContextVar[Operation | None] = contextvars.ContextVar(
    "reproit_operation", default=None
)
# Set in driver work and server work: their calls are not the app's, so the
# hooks call the real system and record nothing.
_quiet: contextvars.ContextVar[bool] = contextvars.ContextVar("reproit_quiet", default=False)

_state = {"mode": "off", "startup_done": False}
_startup = Operation("startup", "startup")
_next_http = itertools.count()
_lock = threading.Lock()


def engine():
    """The engine module. Only called after `init` chose a mode."""
    return _engine


def mode() -> str:
    """`record`, `replay`, or `off`."""
    return _state["mode"]


def init(revision: str) -> str:
    """Chooses the mode once. Raises RuntimeError when replay cannot reach
    the CLI, or when a required capture cannot run (decision 256)."""
    if _engine is None:
        if os.environ.get("REPROIT_MODE") == "replay":
            raise RuntimeError(ENGINE_ERROR)
        return "off"
    runtime = "python " + ".".join(str(part) for part in sys.version_info[:3])
    _state["mode"] = _engine.init(revision, SDK_VERSION, runtime)
    return _state["mode"]


def current() -> Operation | None:
    """The operation of this context. Before startup ends, a call outside a
    request belongs to the startup. After that, to no operation."""
    found = _current.get()
    if found is not None:
        return found
    return None if _state["startup_done"] else _startup


def in_operation() -> Operation | None:
    """The operation that a request or the replay loop set, never the startup."""
    return _current.get()


def enter(operation: Operation) -> contextvars.Token:
    return _current.set(operation)


def leave(token: contextvars.Token) -> None:
    _current.reset(token)


def quiet() -> bool:
    return _quiet.get()


def set_quiet(value: bool) -> contextvars.Token:
    return _quiet.set(value)


def reset_quiet(token: contextvars.Token) -> None:
    _quiet.reset(token)


def next_http_id() -> str:
    return f"h{next(_next_http)}"


def startup_done() -> bool:
    return _state["startup_done"]


def finish_startup() -> None:
    """Ends the startup operation, once: at the end of the ASGI lifespan
    startup, or at the first request of a server with no lifespan."""
    with _lock:
        if _state["startup_done"]:
            return
        _state["startup_done"] = True
    if mode() == "record":
        error = _startup.failure or _startup.logged
        guarded(lambda: _engine.finish_startup(as_json(error)))


def drifted(reason: str | None = None) -> str | None:
    """Why every capture of the process is incomplete: a library hook that
    did not install. The SDK cannot see which operation calls the library.
    With `reason`, records it and marks the running startup."""
    if reason is not None:
        _state["drifted"] = f"{_state['drifted']}. {reason}" if _state.get("drifted") else reason
        if mode() == "record" and not _state["startup_done"]:
            guarded(lambda: _engine.mark_incomplete("startup", reason))
    return _state.get("drifted")


def guarded(work) -> Any:
    """Runs SDK work in record mode. An error is swallowed, so the app never
    sees an SDK fault (fail open)."""
    try:
        return work()
    except Exception:  # noqa: BLE001 - the capture is lost, the app is not affected
        return None


def as_json(value: Any) -> str | None:
    return None if value is None else json.dumps(value, separators=(",", ":"))


def outside_operation_in_replay() -> bool:
    """Clock, randomness, and timers outside any operation in replay need no
    recording, so they use the real source."""
    return mode() == "replay" and current() is None


# Error identities ----------------------------------------------------------


def _project_root() -> str:
    return os.getcwd().replace("\\", "/").rstrip("/") + "/"


def is_app_file(filename: str) -> bool:
    """A file of the app: not the SDK, not the standard library, and not an
    installed package."""
    path = filename.replace("\\", "/")
    if filename.startswith(SDK_ROOT) or path.startswith("<"):
        return False
    parts = path.split("/")
    if "site-packages" in parts or "dist-packages" in parts or ".venv" in parts:
        return False
    return path.startswith(_project_root()) or not os.path.isabs(filename)


def place_at(filename: str, line: int, function: str) -> dict:
    """`frame` is `file:line` relative to the project root with `/`, so a
    capture from any system names the same frame (decision 339)."""
    path = filename.replace("\\", "/")
    root = _project_root()
    fold = path.lower().startswith(root.lower()) if os.name == "nt" else path.startswith(root)
    relative = path[len(root) :] if fold else path
    place = {"frame": f"{relative}:{line}"}
    if function and not function.startswith("<"):
        place["function"] = function[:FUNCTION_CHARS]
    return place


def place_of_traceback(tb) -> dict:
    """The innermost frame of the traceback in app code."""
    found = {"frame": ""}
    while tb is not None:
        code = tb.tb_frame.f_code
        if is_app_file(code.co_filename):
            found = place_at(code.co_filename, tb.tb_lineno, code.co_name)
        tb = tb.tb_next
    return found


def place_of_caller(depth: int = 2) -> dict:
    """The first frame of the caller in app code."""
    frame = sys._getframe(depth)
    while frame is not None:
        code = frame.f_code
        if is_app_file(code.co_filename):
            return place_at(code.co_filename, frame.f_lineno, code.co_name)
        frame = frame.f_back
    return {"frame": ""}


def identity(error_type: str, place: dict, route: str, message: str) -> dict:
    return {
        "error_type": error_type,
        **place,
        "route": route,
        "message": message[:MESSAGE_CHARS],
    }


def error_identity(error: BaseException, route: str) -> dict:
    return identity(
        type(error).__name__, place_of_traceback(error.__traceback__), route, str(error)
    )


def note_error(operation: Operation, error: BaseException) -> None:
    """Records an error that fails the operation, when none is recorded yet."""
    if operation.failure is None:
        operation.failure = error_identity(error, operation.name)


def fail(message: str) -> None:
    """Marks the current operation as failed, for a bug that raises no error.
    The response does not change. The capture is a failure."""
    operation = current()
    if operation is None or operation.failure is not None:
        return
    operation.failure = identity("assertion", place_of_caller(), operation.name, message)


def failure_for(operation: Operation, status: int) -> dict | None:
    """The failure of a finished request: an assertion always, an error only
    with a 5xx status, and an error log with any status (decision 86)."""
    failure, logged = operation.failure, operation.logged
    route = operation.name
    if failure is not None and failure["error_type"] == "assertion":
        return {**failure, "route": route}
    if status >= 500:
        found = failure or logged
        if found is not None:
            return {**found, "route": route}
        return identity(f"http_{status}", {"frame": ""}, route, "")
    return None if logged is None else {**logged, "route": route}


def capturing() -> bool:
    """Whether a failure now is captured, for a health endpoint: record mode
    is on with a public key, the journal is open, and the disk or the sink
    takes a capture. It never raises (decision 242)."""
    if mode() != "record":
        return False
    return bool(guarded(_engine.capturing))
