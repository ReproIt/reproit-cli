"""Opt-in SQL tagger for psycopg 3: connection classes that make tagging cursors.

The tag goes on `str`, `bytes`, and `sql.Composable` queries, not on t-strings, `copy()`, or
`stream()`. A `bytes` or `Composable` query that is tagged already gets the tag twice. The proxy
reads the first one, so that is harmless.
"""

from __future__ import annotations

from collections.abc import Iterable
from typing import Any, Self

from psycopg import (
    AsyncConnection,
    AsyncCursor,
    AsyncServerCursor,
    Connection,
    Cursor,
    ServerCursor,
    sql,
)
from psycopg.abc import Params, Query
from psycopg.rows import Row

from . import _psycopg_tap, _tape
from ._op import tag_sql


def tag_query(conn: Any, query: Query) -> Any:  # Any: psycopg types a str and a Template apart
    """Tags `query` with the current op, or outside an op with the last op of `conn`: a worker of
    `psycopg_pool` runs the `reset=` callback on a returned connection with no op. The proxy drops
    a call of an ended op, but an untagged call makes all ops in flight ambiguous."""
    prefix = tag_sql("")
    if prefix:
        conn._reproit_tag = prefix
    else:
        prefix = getattr(conn, "_reproit_tag", "")
    if not prefix or (isinstance(query, str) and query.startswith("/*reproit:")):
        return query
    if isinstance(query, str):
        return prefix + query
    if isinstance(query, bytes):
        return prefix.encode() + query
    return sql.SQL(prefix) + query if isinstance(query, sql.Composable) else query


class PgCursor(Cursor[Row]):
    def execute(self, query: Query, params: Params | None = None, **kw: Any) -> Self:
        return super().execute(tag_query(self._conn, query), params, **kw)

    def executemany(self, query: Query, params_seq: Iterable[Params], **kw: Any) -> None:
        super().executemany(tag_query(self._conn, query), params_seq, **kw)


class PgAsyncCursor(AsyncCursor[Row]):
    async def execute(self, query: Query, params: Params | None = None, **kw: Any) -> Self:
        return await super().execute(tag_query(self._conn, query), params, **kw)

    async def executemany(self, query: Query, params_seq: Iterable[Params], **kw: Any) -> None:
        await super().executemany(tag_query(self._conn, query), params_seq, **kw)


class PgServerCursor(ServerCursor[Row]):
    """A named cursor sends DECLARE from `execute`. FETCH and CLOSE go through the connection."""

    def execute(self, query: Query, params: Params | None = None, **kw: Any) -> Self:
        return super().execute(tag_query(self._conn, query), params, **kw)


class PgAsyncServerCursor(AsyncServerCursor[Row]):
    async def execute(self, query: Query, params: Params | None = None, **kw: Any) -> Self:
        return await super().execute(tag_query(self._conn, query), params, **kw)


class _Tagged:
    """psycopg sets `cursor_factory` in `__init__`, so a class attribute is not enough. It sends
    BEGIN, COMMIT, and ROLLBACK itself with the private `_exec_command`. Untagged, they would
    make the proxy drop overlapping operations."""

    def _exec_command(self, command: Any, *args: Any, **kw: Any) -> Any:
        # Server-side cursors pass `result_format` and send DECLARE, FETCH, and CLOSE here too.
        run = super()._exec_command(tag_query(self, command), *args, **kw)  # type: ignore[misc]
        if not _tape.enabled():
            return run
        text = command.as_string() if isinstance(command, sql.Composable) else command
        raw = text.encode() if isinstance(text, str) else text
        fmt = args[0] if args else kw.get("result_format", 0)
        return _psycopg_tap.command(self, raw, run, fmt == 0)


class PgConnection(_Tagged, Connection[Row]):
    """Use `PgConnection.connect(url)`, or `connection_class=PgConnection` for a pool."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.cursor_factory = PgCursor
        self.server_cursor_factory = PgServerCursor


class PgAsyncConnection(_Tagged, AsyncConnection[Row]):
    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.cursor_factory = PgAsyncCursor
        self.server_cursor_factory = PgAsyncServerCursor
