"""A minimal FastAPI service wired for Repro It. Without REPROIT_CONTROL the shim does nothing."""

import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import reproit

reproit.install()  # before the app imports datetime, uuid, or an HTTP client

import asyncpg  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI, HTTPException  # noqa: E402


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    # AsyncpgConnection tags each query with the op that made it.
    kw = {"connection_class": reproit.AsyncpgConnection}
    pool = asyncpg.create_pool(os.environ["DATABASE_URL"], min_size=1, max_size=4, **kw)
    async with pool as app.state.pool:
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)  # records each request as one op


@app.get("/orders/{order_id}")
async def order(order_id: int) -> dict[str, int]:
    sql = "SELECT id, total_cents FROM orders WHERE id = $1"
    row = await app.state.pool.fetchrow(sql, order_id)
    if row is None:
        raise HTTPException(status_code=404)
    # assert_invariant never raises: production keeps its answer, and Repro It keeps the capture.
    reproit.assert_invariant(row["total_cents"] >= 0, f"order {order_id} has a negative total")
    return {"id": row["id"], "total_cents": row["total_cents"]}


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
