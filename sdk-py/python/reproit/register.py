"""The one import: `import reproit.register`, before the app imports its
libraries. `python -m reproit.serve` makes it first. It chooses the mode,
opens the startup operation, and installs every hook. A driver adapter
installs when the app loads its library.
"""

from __future__ import annotations

import atexit
import os
import re
import subprocess
import sys
import threading

from . import _mode, _seeded, drivers
from .hooks import clock, env, log, rand

# EX_CONFIG, the code of the other SDKs for a required capture that cannot run.
EXIT_CAPTURE_OFF = 78
# Replay fails closed: without the CLI nothing may run.
EXIT_REPLAY = 70


def revision() -> str:
    """`REPROIT_REVISION`, then `.reproit-revision` (written at build time for
    an image without git), then `git rev-parse HEAD`."""
    if os.environ.get("REPROIT_REVISION"):
        return os.environ["REPROIT_REVISION"]
    # Only record mode stamps captures. Replay runs in the sandbox.
    if os.environ.get("REPROIT_MODE") in ("replay", "off"):
        return ""
    try:
        with open(".reproit-revision", encoding="utf-8") as file:
            return file.read().strip()
    except OSError:
        pass
    try:
        done = subprocess.run(
            ["git", "rev-parse", "HEAD"], capture_output=True, text=True, timeout=5, check=False
        )
    except (OSError, subprocess.SubprocessError):
        return ""
    return done.stdout.strip() if done.returncode == 0 else ""


def capture_required() -> bool:
    """`[capture] required` from the raw text of `reproit.toml`, for a start
    where the engine does not load (decision 267). Any value but false asks."""
    path = os.environ.get("REPROIT_CONFIG") or "reproit.toml"
    try:
        with open(path, encoding="utf-8") as file:
            text = file.read()
    except OSError:
        return False
    section = re.search(r"(?ms)^\s*\[capture\]\s*$(.*?)(?=^\s*\[|\Z)", text)
    found = section and re.search(r"(?m)^\s*required\s*=\s*(\S+)", section.group(1))
    return bool(found) and found.group(1) != "false"


def _stop(message: str, code: int) -> None:
    print(f"reproit: {message}", file=sys.stderr)
    sys.exit(code)


def _fatal(error: BaseException, operation: _mode.Operation | None) -> None:
    route = operation.name if operation is not None else ""
    identity = _mode.error_identity(error, route)
    _mode.guarded(
        lambda: _mode.engine().fatal(operation.id if operation else None, _mode.as_json(identity))
    )


def _watch_fatal() -> None:
    """An exception that ends the process writes its error identity to the
    journal before the exit."""
    previous = sys.excepthook

    def excepthook(kind, error, tb):
        _mode.guarded(lambda: _fatal(error, _mode.current()))
        previous(kind, error, tb)

    sys.excepthook = excepthook
    previous_thread = threading.excepthook

    def thread_excepthook(args):
        if args.exc_value is not None and not isinstance(args.exc_value, SystemExit):
            operation = getattr(args.thread, _STARTED_BY, None)
            _mode.guarded(lambda: _fatal(args.exc_value, operation))
        previous_thread(args)

    threading.excepthook = thread_excepthook
    # The hook of a thread runs outside the context of its work, so a thread
    # keeps the operation that started it.
    real_start = threading.Thread.start

    def start(self):
        _mode.guarded(lambda: setattr(self, _STARTED_BY, _mode.current()))
        return real_start(self)

    threading.Thread.start = start


_STARTED_BY = "_reproit_operation"


def start() -> str:
    """Starts the SDK once and returns the mode."""
    if _mode.ENGINE_ERROR is not None and os.environ.get("REPROIT_MODE") != "off":
        if os.environ.get("REPROIT_MODE") == "replay":
            _stop(_mode.ENGINE_ERROR, EXIT_REPLAY)
        if capture_required():
            _stop(
                f"[capture] required is set, so the app does not start with capture off: "
                f"{_mode.ENGINE_ERROR}. To run without capture, set REPROIT_MODE=off",
                EXIT_CAPTURE_OFF,
            )
        print(f"reproit: {_mode.ENGINE_ERROR}", file=sys.stderr)
    try:
        mode = _mode.init(revision())
    except RuntimeError as error:
        replay = os.environ.get("REPROIT_MODE") == "replay"
        _stop(str(error), EXIT_REPLAY if replay else EXIT_CAPTURE_OFF)
    if mode == "off":
        # Record mode is off with no redaction key, but the app's log lines
        # are still masked. REPROIT_MODE=off turns off the whole SDK.
        if os.environ.get("REPROIT_MODE") != "off" and _mode.ENGINE_ERROR is None:
            log.install(notes=False, masks=_mode.engine().masks_app_logs())
        return mode
    engine = _mode.engine()
    _seeded.load()
    clock.install()
    rand.install()
    log.install(notes=engine.error_logs(), masks=engine.masks_app_logs())
    drivers.install_all()
    _watch_fatal()
    if mode == "record":
        # A clean exit deletes the journal when nothing in it is unfinished.
        atexit.register(lambda: _mode.guarded(lambda: engine.finish_clean(False)))
    # Last: the hooks above read the environment while they install.
    env.install()
    return mode


MODE = start()
