"""Opt-in SQL tagger for psycopg2: a connection class whose cursors tag each query.

psycopg2 sends BEGIN, COMMIT, and ROLLBACK from C, where no subclass sees them. The proxy gives
such a COMMIT to the op of the last tagged statement on the connection.
"""

from __future__ import annotations

from collections.abc import Iterable
from functools import cache
from typing import Any

from psycopg2 import extensions, sql

from ._op import tag_sql


def _tagged(query: Any) -> Any:
    if isinstance(query, str):
        return tag_sql(query)
    if not (prefix := tag_sql("")):
        return query
    if isinstance(query, bytes):
        return prefix.encode() + query
    return sql.SQL(prefix) + query if isinstance(query, sql.Composable) else query


@cache
def _tagging(factory: type[Any]) -> type[Any]:
    """`factory` with tagged queries, so that cursors such as `RealDictCursor` stay what they are.
    `execute_values` and `execute_batch` end in `execute`."""

    class Tagging(factory):  # type: ignore[misc]
        def execute(self, query: Any, vars: Any = None) -> Any:
            return super().execute(_tagged(query), vars)

        def executemany(self, query: Any, vars_list: Iterable[Any]) -> Any:
            return super().executemany(_tagged(query), vars_list)

    Tagging.__name__ = Tagging.__qualname__ = factory.__name__
    return Tagging


class Psycopg2Connection(extensions.connection):  # type: ignore[misc]
    """Use `psycopg2.connect(url, connection_factory=Psycopg2Connection)`. With SQLAlchemy, pass
    `connect_args={"connection_factory": Psycopg2Connection}`."""

    def cursor(self, name: str | None = None, cursor_factory: Any = None, **kw: Any) -> Any:
        factory = cursor_factory or self.cursor_factory or extensions.cursor
        if isinstance(factory, type):
            factory = _tagging(factory)
        return super().cursor(name, cursor_factory=factory, **kw)
