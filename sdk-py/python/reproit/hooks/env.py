"""Environment. Replaces reads of `os.environ`, which `os.getenv` uses.

Record mode returns the real value, and the capture stores its mask when it
is a secret. Replay returns the recorded value, so an unhooked call never
gets a real host, password, or token. A read with no recording stops replay
with `diverged: env NAME`. Writes, deletes, and key listing go to the real
environment.

A read by the standard library or the server (uvicorn) is runtime work, not
the app's: Python and asyncio read variables that depend on the host, and
replay runs no uvicorn.
"""

from __future__ import annotations

import os
import sys

from .. import _mode, hook

# Frames between the app and the hook: `os.getenv`, `Mapping.get`, `in`.
_PASS_THROUGH = {"os", "_collections_abc", "collections.abc"}
RUNTIME_MODULES = frozenset(sys.stdlib_module_names) | {"uvicorn"}


def _runtime_read() -> bool:
    frame = sys._getframe(2)
    while frame is not None:
        module = frame.f_globals.get("__name__", "")
        if module not in _PASS_THROUGH and not module.startswith("reproit."):
            return module.split(".")[0] in RUNTIME_MODULES
        frame = frame.f_back
    return True


class Environ(os._Environ):
    """`os.environ` with hooked reads."""

    def __getitem__(self, name: str) -> str:
        real = super().__getitem__
        if hook.passthrough() or _mode.outside_operation_in_replay() or _runtime_read():
            return real(name)

        def live():
            try:
                value = real(name)
            except KeyError:
                raise LookupError("not_present") from None
            return {"value": value}, value

        def replayed(recorded) -> str:
            value = recorded.get("value") if isinstance(recorded, dict) else None
            return value if isinstance(value, str) else ""

        try:
            return hook.effect_sync(
                lambda: {"kind": "env", "call": {"name": name}},
                live,
                replayed,
                error_of=lambda _error: "not_present",
                error_from=lambda _recorded: LookupError("not_present"),
            )
        except LookupError:
            raise KeyError(name) from None


def install() -> None:
    os.environ.__class__ = Environ
