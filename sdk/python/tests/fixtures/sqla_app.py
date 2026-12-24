"""SQLAlchemy example for the tests, with asyncpg or with `DRIVER=psycopg`. SQLAlchemy with asyncpg
prepares each statement once per connection and reuses it in later requests. `/item/{n}` reads
the order with ID `n` and fails when it has no price. `/stream/{n}` reads it with a server-side
cursor. The pool has 2 connections, so concurrent requests reuse statements."""

import os

import reproit

reproit.install()

import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402
from sqlalchemy import text  # noqa: E402
from sqlalchemy.ext.asyncio import create_async_engine  # noqa: E402

driver = os.environ.get("DRIVER", "asyncpg")
url = os.environ["DATABASE_URL"].replace("postgres://", f"postgresql+{driver}://", 1)
if driver == "asyncpg":
    args = {"connection_class": reproit.AsyncpgConnection}
else:
    args = {"async_creator_fn": reproit.PgAsyncConnection.connect}
engine = create_async_engine(url, pool_size=2, max_overflow=0, connect_args=args)
app = FastAPI()
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/item/{n}")
async def item(n: int) -> int:
    async with engine.connect() as conn:
        row = (
            await conn.execute(text("SELECT price_cents FROM orders WHERE id = :n"), {"n": n})
        ).one()
        price: int = row.price_cents * 2  # The bug: an order without a price.
        return price


@app.get("/stream/{n}")
async def stream(n: int) -> int:
    async with engine.connect() as conn:
        sql = text("SELECT price_cents FROM orders WHERE id = :n")
        rows = [row async for row in await conn.stream(sql, {"n": n})]
        price: int = rows[0].price_cents * 2
        return price


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
