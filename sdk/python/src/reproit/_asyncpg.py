"""Opt-in SQL tagger for asyncpg: pass `connection_class=AsyncpgConnection` to `asyncpg.connect`
or `asyncpg.create_pool`. Pool calls use it too. The tag differs for each op, so asyncpg caches
one statement for each op and query, inside its size limit."""

from __future__ import annotations

from collections.abc import AsyncIterator, Generator
from typing import Any

import asyncpg

from . import _asyncpg_tap, _tape
from ._op import current, real_uuid4, tag_sql


def _op_id() -> str | None:
    op = current()
    return op.id if op and op.tagging else None


class OpStatement:
    """A prepared statement that is prepared again, with the new op's tag, when a later op uses
    it. The proxy gives a Bind of a named statement the tag of its Parse, and SQLAlchemy keeps
    one statement per connection and query for all requests. Without this, every request after
    the first would go to the op that prepared the statement."""

    def __init__(self, conn: asyncpg.Connection, query: str, kw: dict[str, Any]) -> None:
        self._conn, self._query, self._kw = conn, query, kw
        self._stmt: Any = None
        self._op: str | None = None

    async def _prepare(self) -> Any:
        kw = self._kw
        if self._stmt is not None and kw.get("name"):
            # The server already has a statement with this name. A new unique one is safe with
            # PgBouncer too, which is why an app sets names.
            kw = {**kw, "name": f"__reproit_{real_uuid4().hex}__"}
        self._op = _op_id()
        self._stmt = await asyncpg.Connection.prepare(self._conn, tag_sql(self._query), **kw)
        return self._stmt

    async def _current(self) -> Any:
        if self._stmt is None or self._op != _op_id():
            return await self._prepare()
        return self._stmt

    async def fetch(self, *args: Any, **kw: Any) -> Any:
        return await (await self._current()).fetch(*args, **kw)

    async def fetchrow(self, *args: Any, **kw: Any) -> Any:
        return await (await self._current()).fetchrow(*args, **kw)

    async def fetchval(self, *args: Any, **kw: Any) -> Any:
        return await (await self._current()).fetchval(*args, **kw)

    async def fetchmany(self, args: Any, **kw: Any) -> Any:
        return await (await self._current()).fetchmany(args, **kw)

    async def executemany(self, args: Any, **kw: Any) -> Any:
        return await (await self._current()).executemany(args, **kw)

    async def explain(self, *args: Any, **kw: Any) -> Any:
        return await (await self._current()).explain(*args, **kw)

    def cursor(self, *args: Any, **kw: Any) -> _OpCursor:
        return _OpCursor(self, args, kw)

    def __getattr__(self, name: str) -> Any:
        # get_attributes, get_statusmsg, get_parameters, and the rest read the last statement.
        return getattr(self._stmt, name)


class _OpCursor:
    """`stmt.cursor(...)`, awaited or iterated with `async for`, on the statement of the op."""

    def __init__(self, stmt: OpStatement, args: tuple[Any, ...], kw: dict[str, Any]) -> None:
        self._stmt, self._args, self._kw = stmt, args, kw

    async def _open(self) -> Any:
        return await (await self._stmt._current()).cursor(*self._args, **self._kw)

    def __await__(self) -> Generator[Any, None, Any]:
        return self._open().__await__()

    async def __aiter__(self) -> AsyncIterator[Any]:
        factory = (await self._stmt._current()).cursor(*self._args, **self._kw)
        async for row in factory:
            yield row


class AsyncpgConnection(asyncpg.Connection):  # type: ignore[misc]
    __slots__ = ("_reproit_tap",)

    def __init__(self, protocol: Any, transport: Any, *args: Any, **kw: Any) -> None:
        super().__init__(protocol, transport, *args, **kw)
        self._reproit_tap = _asyncpg_tap.attach(protocol, transport) if _tape.enabled() else None
        if self._reproit_tap and self._reproit_tap.broken:
            # The slot is in the base class.
            self._protocol = _asyncpg_tap.Untapped(protocol, transport)  # type: ignore[misc]

    async def execute(self, query: str, *args: Any, **kw: Any) -> Any:
        return await super().execute(tag_sql(query), *args, **kw)

    async def executemany(self, command: str, args: Any, **kw: Any) -> Any:
        return await super().executemany(tag_sql(command), args, **kw)

    async def fetch(self, query: str, *args: Any, **kw: Any) -> Any:
        return await super().fetch(tag_sql(query), *args, **kw)

    async def fetchrow(self, query: str, *args: Any, **kw: Any) -> Any:
        return await super().fetchrow(tag_sql(query), *args, **kw)

    async def fetchval(self, query: str, *args: Any, **kw: Any) -> Any:
        return await super().fetchval(tag_sql(query), *args, **kw)

    async def fetchmany(self, command: str, args: Any, **kw: Any) -> Any:
        return await super().fetchmany(tag_sql(command), args, **kw)

    async def prepare(self, query: str, **kw: Any) -> OpStatement:
        stmt = OpStatement(self, query, kw)
        await stmt._prepare()
        return stmt

    def cursor(self, query: str, *args: Any, **kw: Any) -> Any:
        return super().cursor(tag_sql(query), *args, **kw)
