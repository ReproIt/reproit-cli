"""Driver adapters, one module for each library (see "Python SDK" in the
design). A module here is found by its file, so an adapter needs no edit
outside its own file, its `compat.json` entry, and its tests.

Each adapter module defines:

- `LIBRARIES`: the import names whose load installs it, as `("asyncpg",)`.
- `install(module)`: patches the loaded library with `reproit.hook`.

An adapter module must not import its library at the top: the SDK loads
no library at start that the app has not loaded (decision 357). The SDK
installs an adapter when the app first imports one of its libraries, or at
once when the library is already loaded. The install runs as driver work,
so the library's own clock, randomness, and environment reads at load are
not the app's calls.
"""

from __future__ import annotations

import importlib
import importlib.abc
import pkgutil
import sys
from collections.abc import Callable
from types import ModuleType

from .. import _mode, hook

Install = Callable[[ModuleType], None]

# The import names that wait for their load, and the installs of each.
_waiting: dict[str, list[Install]] = {}


def _run(install: Install, module: ModuleType) -> None:
    with hook.driver_work():
        try:
            install(module)
        except Exception as error:  # noqa: BLE001 - a library that changed is not patched
            reason = f"the hook of {module.__name__} did not install: {error}"
            print(f"reproit: {reason}", file=sys.stderr)
            _mode.drifted(reason)


class _Loaded(importlib.abc.MetaPathFinder):
    """Wraps the loader of each waiting library, so its install runs right
    after the library loads and before the app gets it."""

    def find_spec(self, name, path, target=None):
        if name not in _waiting:
            return None
        for finder in sys.meta_path:
            if finder is self or not hasattr(finder, "find_spec"):
                continue
            spec = finder.find_spec(name, path, target)
            if spec is not None and spec.loader is not None:
                break
        else:
            return None
        real = spec.loader.exec_module

        def exec_module(module: ModuleType) -> None:
            real(module)
            for install in _waiting.pop(name, []):
                _run(install, module)

        spec.loader.exec_module = exec_module
        return spec


def on_import(name: str, install: Install) -> None:
    """Runs `install(module)` when the app imports `name`, or now when it is
    already loaded."""
    loaded = sys.modules.get(name)
    if loaded is not None:
        _run(install, loaded)
        return
    _waiting.setdefault(name, []).append(install)
    if not any(isinstance(finder, _Loaded) for finder in sys.meta_path):
        sys.meta_path.insert(0, _Loaded())


def install_all() -> None:
    """Installs each adapter of this package when its library loads."""
    for found in pkgutil.iter_modules(__path__):
        adapter = importlib.import_module(f"{__name__}.{found.name}")
        for library in getattr(adapter, "LIBRARIES", ()):
            on_import(library, adapter.install)
