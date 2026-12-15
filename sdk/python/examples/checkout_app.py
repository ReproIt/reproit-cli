"""Concurrency example for the tests, in the shape of a staging checkout service. `/health` reads
Postgres and Redis. Each checkout waits for a second one, so the two overlap, then uses Redis
through redis-py (asyncio and sync), reads Postgres, and fails. `NO_REDIS_TAG=1` turns the Redis
tagger off."""

import asyncio
import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import reproit

reproit.install()
if not os.environ.get("NO_REDIS_TAG"):
    reproit.instrument_redis()

import asyncpg  # noqa: E402
import redis  # noqa: E402
import redis.asyncio  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402

DSN = os.environ["DATABASE_URL"]
cache = redis.asyncio.Redis.from_url(os.environ["REDIS_URL"])
sync_cache = redis.Redis.from_url(os.environ["REDIS_URL"])
barrier = asyncio.Barrier(2)


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    kw = {"connection_class": reproit.AsyncpgConnection}
    async with asyncpg.create_pool(DSN, min_size=2, max_size=4, **kw) as app.state.pool:
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/health")
async def health() -> dict[str, bool]:
    await app.state.pool.fetchval("SELECT 1")
    flags = await asyncio.gather(
        cache.get("maintenance"), asyncio.to_thread(sync_cache.get, "maintenance")
    )
    return {"ok": True, "maintenance": b"1" in flags}


@app.get("/checkout/{n}")
async def checkout(n: int) -> int:
    await barrier.wait()
    await asyncio.gather(
        cache.incr(f"rl:{n}"), asyncio.to_thread(sync_cache.set, f"cart:{n}", f"mark{n}")
    )
    await cache.get(f"cart:{n}")
    await app.state.pool.fetch("SELECT pg_sleep(0.05)")
    row = await app.state.pool.fetchrow("SELECT NULL::int AS price_cents")
    price: int = row["price_cents"] * 2  # The bug: a product without a price.
    return price


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
