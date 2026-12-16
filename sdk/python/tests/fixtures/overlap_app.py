"""Concurrency example for the tests. Each request runs two overlapping Postgres queries, one
through asyncpg and one through psycopg, and then fails. `NO_TAG=1` turns the taggers off."""

import asyncio
import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import reproit

reproit.install()

import asyncpg  # noqa: E402
import psycopg  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402

DSN = os.environ["DATABASE_URL"]
TAGGED = not os.environ.get("NO_TAG")
barrier = asyncio.Barrier(2)  # No request queries before both have started, so the ops overlap.


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    kw = {"connection_class": reproit.AsyncpgConnection} if TAGGED else {}
    async with asyncpg.create_pool(DSN, min_size=2, max_size=4, **kw) as app.state.pool:
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/o/{n}")
async def overlap(n: int) -> None:
    await barrier.wait()
    connection = reproit.PgAsyncConnection if TAGGED else psycopg.AsyncConnection

    async def with_psycopg() -> None:
        async with await connection.connect(DSN) as conn:
            await conn.execute(f"SELECT pg_sleep(0.2), 'mark{n}'")  # type: ignore[arg-type]

    await asyncio.gather(
        app.state.pool.fetch(f"SELECT pg_sleep(0.3), $1::int, 'mark{n}'", n), with_psycopg()
    )
    raise RuntimeError(f"boom {n}")


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
