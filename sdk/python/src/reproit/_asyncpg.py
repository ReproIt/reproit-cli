"""Opt-in SQL tagger for asyncpg: pass `connection_class=AsyncpgConnection` to `asyncpg.connect`
or `asyncpg.create_pool`. Pool calls use it too.

A connection to the Repro It proxy names its op with a hold (`_asyncpg_hold`), so its statements
are the same for each op. Any other connection gets a tag in the SQL text. The tag differs for
each op, so asyncpg then caches one statement for each op and query, inside its size limit."""

from __future__ import annotations

import contextlib
from collections.abc import AsyncIterator, Generator
from typing import Any

import asyncpg

from . import _asyncpg_hold, _asyncpg_tap, _tape
from ._asyncpg_hold import Holder, op_id
from ._op import real_uuid4, tag_sql


class OpStatement:
    """A prepared statement that is prepared again, with the new op's tag, when a later op uses
    it. The proxy gives a Bind of a named statement the tag of its Parse, and SQLAlchemy keeps
    one statement per connection and query for all requests. Without this, every request after
    the first would go to the op that prepared the statement. With a hold it stays prepared,
    because the hold names the op at each use."""

    def __init__(self, conn: AsyncpgConnection, query: str, kw: dict[str, Any]) -> None:
        self._conn, self._query, self._kw = conn, query, kw
        self._stmt: Any = None
        self._op: str | None = None

    async def _prepare(self) -> Any:
        kw = self._kw
        if self._stmt is not None and kw.get("name"):
            # The server already has a statement with this name. A new unique one is safe with
            # PgBouncer too, which is why an app sets names.
            kw = {**kw, "name": f"__reproit_{real_uuid4().hex}__"}
        self._op = op_id()
        sql = self._conn._reproit_sql(self._query)
        self._stmt = await asyncpg.Connection.prepare(self._conn, sql, **kw)
        return self._stmt

    async def _current(self) -> Any:
        stale = self._op != op_id() and not isinstance(self._conn._protocol, Holder)
        if self._stmt is None or stale:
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
        elif self._reproit_tap is None and _asyncpg_hold.at_proxy(transport):
            self._protocol = Holder(protocol, transport)  # type: ignore[assignment,misc]

    def _reproit_sql(self, query: str) -> str:
        """The text of a statement that asyncpg prepares."""
        return query if isinstance(self._protocol, Holder) else tag_sql(query)

    def _reproit_lookup(self) -> contextlib.AbstractContextManager[None]:
        held = isinstance(self._protocol, Holder)
        return self._protocol.lookup() if held else contextlib.nullcontext()

    async def _introspect_types(self, typeoids: Any, timeout: Any) -> Any:
        with self._reproit_lookup():
            return await super()._introspect_types(typeoids, timeout)

    async def _introspect_type(self, typename: str, schema: str) -> Any:
        with self._reproit_lookup():
            return await super()._introspect_type(typename, schema)

    async def execute(self, query: str, *args: Any, **kw: Any) -> Any:
        # Without arguments it is a simple query, which nothing caches. Its tag also owns the
        # BEGIN and ROLLBACK of a transaction, which a hold does not own.
        sql = self._reproit_sql(query) if args else tag_sql(query)
        return await super().execute(sql, *args, **kw)

    async def executemany(self, command: str, args: Any, **kw: Any) -> Any:
        return await super().executemany(self._reproit_sql(command), args, **kw)

    async def fetch(self, query: str, *args: Any, **kw: Any) -> Any:
        return await super().fetch(self._reproit_sql(query), *args, **kw)

    async def fetchrow(self, query: str, *args: Any, **kw: Any) -> Any:
        return await super().fetchrow(self._reproit_sql(query), *args, **kw)

    async def fetchval(self, query: str, *args: Any, **kw: Any) -> Any:
        return await super().fetchval(self._reproit_sql(query), *args, **kw)

    async def fetchmany(self, command: str, args: Any, **kw: Any) -> Any:
        return await super().fetchmany(self._reproit_sql(command), args, **kw)

    async def prepare(self, query: str, **kw: Any) -> OpStatement:
        stmt = OpStatement(self, query, kw)
        await stmt._prepare()
        return stmt

    def cursor(self, query: str, *args: Any, **kw: Any) -> Any:
        return super().cursor(self._reproit_sql(query), *args, **kw)
