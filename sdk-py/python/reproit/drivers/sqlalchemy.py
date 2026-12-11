"""SQLAlchemy 2 (see "Python SDK" in the design, decision 404).

SQLAlchemy reaches the database through its driver, whose adapter records
each statement. This adapter marks SQLAlchemy's own work as driver work
(decision 251), because when it runs depends on what earlier requests did,
which a replay of the prefix does not make again:

- `Pool.connect`: taking a connection from the pool, making one, the first
  connect queries of the dialect, and the pre-ping.
- `Compiled.__init__`: compiling a statement, which reads the clock. The
  compiled cache holds what earlier requests compiled.
"""

from __future__ import annotations

import importlib

from .. import hook

LIBRARIES = ("sqlalchemy",)


def _quiet(real):
    def run(*args, **kwargs):
        with hook.driver_work():
            return real(*args, **kwargs)

    return run


def install(sqlalchemy) -> None:
    # `import sqlalchemy` loads both, so no other library loads here.
    pool = importlib.import_module("sqlalchemy.pool.base").Pool
    compiled = importlib.import_module("sqlalchemy.sql.compiler").Compiled
    connect, init = pool.__dict__["connect"], compiled.__dict__["__init__"]
    pool.connect = _quiet(connect)
    compiled.__init__ = _quiet(init)
