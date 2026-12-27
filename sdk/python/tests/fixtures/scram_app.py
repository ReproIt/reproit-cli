"""Every request logs in to Postgres again, so asyncpg makes a SCRAM nonce inside the op, and
stores values from `secrets`, `uuid`, and the clock. A replay with other values diverges."""

import datetime
import os
import secrets
import time
import uuid

import reproit

reproit.install()

import asyncpg  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402

app = FastAPI()
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/")
async def root() -> None:
    return None


@app.get("/orders/{order_id}")
async def order(order_id: int) -> int:
    pg = await asyncpg.connect(
        os.environ["DATABASE_URL"], connection_class=reproit.AsyncpgConnection
    )
    try:
        args = (
            secrets.token_bytes(24),
            secrets.token_hex(16),
            uuid.uuid4(),
            getattr(uuid, "uuid7", uuid.uuid4)(),
            [time.time(), datetime.datetime.now().timestamp()],
        )
        await pg.execute("INSERT INTO seen VALUES ($1, $2, $3, $4, $5)", *args)
        price = await pg.fetchval("SELECT price_cents FROM orders WHERE id = $1", order_id)
        return int(price) * 2  # The bug: an order with no price.
    finally:
        await pg.close()


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
