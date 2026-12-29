"""The identity of an exception of the app, also of one that Django or Flask answers itself."""

from __future__ import annotations

import contextlib
import os
import sys
import sysconfig
import traceback
from typing import Any

from . import _op

_NOT_APP = (os.path.dirname(__file__), sysconfig.get_paths()["stdlib"])
_DEP_MARKERS = ("site-packages", "dist-packages", ".venv")
# The module and the name of the signal that a framework sends for an unhandled exception.
_SIGNALS = (
    ("django.core.signals", "got_request_exception"),
    ("flask.signals", "got_request_exception"),
)
_watching: set[str] = set()


def is_app_file(path: str) -> bool:
    """True for a real path in the folder of the app that is no dependency."""
    cwd = os.path.realpath(os.getcwd()) + os.sep
    vendored = any(marker in path for marker in _DEP_MARKERS)
    return path.startswith(cwd) and not path.startswith(_NOT_APP) and not vendored


def error_identity(exc: BaseException) -> dict[str, Any]:
    """The exception type, its message, and the innermost frame in app code. Never raises, because
    an error here would replace the one of the app."""
    frame = None
    with contextlib.suppress(Exception):  # The working directory can be gone, for example.
        cwd = os.path.realpath(os.getcwd())
        for entry in traceback.extract_tb(exc.__traceback__):
            path = os.path.realpath(entry.filename)
            if is_app_file(path):
                frame = f"{os.path.relpath(path, cwd)}:{entry.lineno}"
    return {"kind": type(exc).__name__, "message": _op.text_of(exc), "frame": frame}


def _note_unhandled(*_: Any, **_kw: Any) -> None:
    """The framework sends the signal in the context of the request, so the op is the right one
    also when requests overlap. Neither sends it for an exception that is a 4xx answer."""
    exc, op = sys.exc_info()[1], _op.current()
    if op is not None and exc is not None:
        op.unhandled = error_identity(exc)


def watch_frameworks() -> None:
    """Connect to Django and Flask once, when the app has imported them. Else this is a lookup."""
    for module, name in _SIGNALS:
        if module in _watching:
            continue
        # An import that still runs in another thread has no signal yet. The next request sees it.
        if (signal := getattr(sys.modules.get(module), name, None)) is not None:
            signal.connect(_note_unhandled, weak=False)
            _watching.add(module)
