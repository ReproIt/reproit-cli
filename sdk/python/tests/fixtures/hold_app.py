"""Shared-statement race for the tests. Many requests use a small asyncpg pool and one prepared
statement, each with its own mark, and every third one fails. `PG_SSL` is the TLS mode."""

import asyncio
import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from typing import Any

import reproit

reproit.install()

import asyncpg  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402

DSN = os.environ["DATABASE_URL"]
POOLED = "SELECT $1::text || ':pooled', $2::int[], pg_sleep(0.005)"
ROWS = "SELECT $1::text || ':cursor' || g FROM generate_series(1, 3) g"
SHARED = "SELECT $1::text || ':shared'"


async def check(conn: Any) -> None:
    """The test is about holds, and about TLS when it asks for it."""
    assert type(conn._protocol).__name__ == "Holder"
    secure = conn._transport.get_extra_info("ssl_object") is not None
    assert secure == (os.environ["PG_SSL"] == "require")


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    kw: dict[str, Any] = {"connection_class": reproit.AsyncpgConnection}
    kw["ssl"] = os.environ["PG_SSL"]
    conn = await asyncpg.connect(DSN, **kw)
    app.state.shared, app.state.lock = await conn.prepare(SHARED), asyncio.Lock()
    async with asyncpg.create_pool(DSN, min_size=1, max_size=3, init=check, **kw) as app.state.pool:
        yield
    await conn.close()


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/r/{n}")
async def race(n: int) -> None:
    mark = f"m{n}x"
    async with app.state.pool.acquire() as conn:
        await conn.fetch(POOLED, mark, [n])
        async with conn.transaction(), conn.transaction():  # BEGIN and a savepoint.
            assert len([row async for row in conn.cursor(ROWS, mark, prefetch=2)]) == 3
        if n % 40 == 1:
            await conn.reload_schema_state()
    for _ in range(2):  # Other requests run between the two.
        await app.state.pool.fetchrow(POOLED, mark, [n])
    async with app.state.lock:
        await app.state.shared.fetch(mark)
    if n % 3 == 0:
        raise RuntimeError(f"boom {n}")


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
