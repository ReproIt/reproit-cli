"""SQLAlchemy 2 (see "Python SDK" in the design, decision 404).

SQLAlchemy reaches the database through its driver, whose adapter records
each statement. This adapter marks SQLAlchemy's own work as driver work
(decision 251), because when it runs depends on what earlier requests did,
which a replay of the prefix does not make again:

- `Pool.connect`: taking a connection from the pool, making one, the first
  connect queries of the dialect, and the pre-ping.
- `Compiled.__init__`: compiling a statement, which reads the clock. The
  compiled cache holds what earlier requests compiled.
- The clock stamps of the asyncpg dialect's statement and schema caches
  (decision 432). Its statement cache holds what earlier requests prepared.
"""

from __future__ import annotations

import contextlib
import importlib

from .. import hook

LIBRARIES = ("sqlalchemy",)


def _quiet(real):
    def run(*args, **kwargs):
        with hook.driver_work():
            return real(*args, **kwargs)

    return run


class _StampClock:
    """The `time` module of the asyncpg dialect, whose reads are driver work."""

    def __init__(self, real) -> None:
        self._real = real

    def time(self) -> float:
        with hook.driver_work():
            return self._real.time()

    def __getattr__(self, name: str):
        return getattr(self._real, name)


def install(sqlalchemy) -> None:
    # `import sqlalchemy` loads both, so no other library loads here.
    pool = importlib.import_module("sqlalchemy.pool.base").Pool
    compiled = importlib.import_module("sqlalchemy.sql.compiler").Compiled
    connect, init = pool.__dict__["connect"], compiled.__dict__["__init__"]
    pool.connect = _quiet(connect)
    compiled.__init__ = _quiet(init)
    # The dialect module imports asyncpg only when an engine uses it.
    with contextlib.suppress(ImportError):
        dialect = importlib.import_module("sqlalchemy.dialects.postgresql.asyncpg")
        if not isinstance(dialect.time, _StampClock):
            dialect.time = _StampClock(dialect.time)
