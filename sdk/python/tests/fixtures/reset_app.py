"""psycopg_pool example for the tests. The pool runs its `reset=` callback in a worker task, which
has no op. `/fail/{n}` fails after its query, and `/ok/{n}` does not."""

import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from typing import Any

import reproit

reproit.install()

import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402
from psycopg_pool import AsyncConnectionPool  # noqa: E402


async def reset(conn: Any) -> None:
    await conn.execute("SELECT 'reset'")
    await conn.commit()


@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    app.state.pool = AsyncConnectionPool(
        os.environ["DATABASE_URL"],
        connection_class=reproit.PgAsyncConnection,
        min_size=4,
        reset=reset,
        open=False,
    )
    async with app.state.pool:
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/{route}/{n}")
async def query(route: str, n: int) -> int:
    async with app.state.pool.connection() as conn:
        await conn.execute("SELECT pg_sleep(0.02), %s::text", [f"mark{n}"])
    if route == "fail":
        raise RuntimeError(f"boom {n}")
    return n


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
