"""Pool example for the tests. `/sum` and `/fail` pass an `int[]` parameter, so asyncpg looks up
the array type with its own untagged SQL on each new connection. `/fail` raises after the query.
`/orders` (a UUID parameter) and `/named` (a text parameter) are for `reproit create`."""

import os
import uuid
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import reproit

reproit.install()

import asyncpg  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402

DSN = os.environ["DATABASE_URL"]


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    kw = {"connection_class": reproit.AsyncpgConnection}
    size = int(os.environ["POOL_SIZE"])
    async with asyncpg.create_pool(DSN, min_size=1, max_size=size, **kw) as app.state.pool:
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/sum/{n}")
async def total(n: int) -> int:
    values: list[int] = await app.state.pool.fetchval("SELECT $1::int[]", [n, 1])
    return sum(values)


@app.get("/fail/{n}")
async def fail(n: int) -> int:
    values: list[int] = await app.state.pool.fetchval("SELECT $1::int[]", [n, 1])
    return values[2]  # The bug: an index past the end.


@app.get("/orders/{order_id}")
async def order(order_id: uuid.UUID) -> int:
    row = await app.state.pool.fetchrow("SELECT price_cents FROM orders WHERE id = $1", order_id)
    return int(row["price_cents"]) * 2


@app.get("/named/{item}")
async def named(item: str) -> int:
    row = await app.state.pool.fetchrow("SELECT price_cents FROM orders WHERE item = $1", item)
    return int(row["price_cents"]) * 2


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
