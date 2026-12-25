"""An asyncpg cursor at startup and in a request. The driver sends Parse and Bind in round trips of
their own, and it waits without end when replay answers one with the reply of the other."""

import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import reproit

reproit.install()

import asyncpg  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402

SQL = "SELECT id, item FROM orders ORDER BY id"


async def first(pool: asyncpg.Pool) -> str:
    async with pool.acquire() as conn, conn.transaction():
        cursor = await (await conn.prepare(SQL)).cursor()
        [row] = await cursor.fetch(1)
        return str(row["item"])


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    async with asyncpg.create_pool(
        os.environ["DATABASE_URL"], min_size=1, connection_class=reproit.AsyncpgConnection
    ) as app.state.pool:
        await first(app.state.pool)
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/fail")
async def boom() -> None:
    raise RuntimeError(f"no stock of {await first(app.state.pool)}")


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
