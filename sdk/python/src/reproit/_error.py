"""The identity of an exception of the app, also of one that Django turns into a response."""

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
_watching = False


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


def _note_unhandled(**_: Any) -> None:
    """Django sends the signal in the context of the request, so the op is the right one also when
    requests overlap. It does not send it for an `Http404` or a `PermissionDenied`."""
    exc, op = sys.exc_info()[1], _op.current()
    if op is not None and exc is not None:
        op.unhandled = error_identity(exc)


def watch_django() -> None:
    """Connect to Django once, when the app has imported it. Without Django this is one lookup."""
    global _watching
    if _watching:
        return
    signals = sys.modules.get("django.core.signals")
    # An import that still runs in another thread has no signal yet. The next request sees it.
    if (signal := getattr(signals, "got_request_exception", None)) is not None:
        signal.connect(_note_unhandled, weak=False, dispatch_uid="reproit")
        _watching = True
