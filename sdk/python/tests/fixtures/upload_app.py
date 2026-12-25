"""An upload over the body limit that runs while another request is in flight. `/fail` waits until
the upload has made its calls, and then fails, so its capture must hold only its own calls."""

import asyncio
import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import reproit

reproit.install()
reproit.instrument_redis()

import asyncpg  # noqa: E402
import httpx  # noqa: E402
import redis.asyncio as aredis  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI, Request  # noqa: E402

failing, uploaded = asyncio.Semaphore(0), asyncio.Semaphore(0)


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    app.state.redis = aredis.from_url(os.environ["REDIS_URL"])
    async with asyncpg.create_pool(
        os.environ["DATABASE_URL"], min_size=2, connection_class=reproit.AsyncpgConnection
    ) as app.state.pool:
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)


async def calls(mark: str) -> None:
    await app.state.pool.fetchval("SELECT $1::text", mark)
    await app.state.redis.get(mark)
    async with httpx.AsyncClient() as client:
        await client.get(f"{os.environ['MOCK_URL']}/{mark}")


@app.get("/fail/{n}")
async def fail(n: int) -> None:
    await calls(f"fail{n}")
    failing.release()
    await uploaded.acquire()
    raise RuntimeError(f"boom {n}")


@app.post("/upload/{n}")
async def upload(n: int, request: Request, error: bool = False) -> int:
    if not error:
        await failing.acquire()
    size = len(await request.body())
    await calls(f"upload{n}")
    if error:
        raise RuntimeError("bad upload")
    uploaded.release()
    return size


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
