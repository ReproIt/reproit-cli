"""Opt-in SQL tagger for asyncpg: pass `connection_class=AsyncpgConnection` to `asyncpg.connect`
or `asyncpg.create_pool`. Pool calls use it too. The tag differs for each op, so asyncpg caches
one statement for each op and query, inside its size limit."""

from __future__ import annotations

from typing import Any

import asyncpg

from ._op import tag_sql


class AsyncpgConnection(asyncpg.Connection):  # type: ignore[misc]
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

    async def prepare(self, query: str, **kw: Any) -> Any:
        return await super().prepare(tag_sql(query), **kw)

    def cursor(self, query: str, *args: Any, **kw: Any) -> Any:
        return super().cursor(tag_sql(query), *args, **kw)
