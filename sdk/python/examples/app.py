"""E2E example app. `reproit.install()` runs first so the clock and UUID hooks see every import."""

import datetime
import os
import uuid

import reproit

reproit.install()

import httpx  # noqa: E402
import psycopg  # noqa: E402
import redis.asyncio as aioredis  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402

app = FastAPI()
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/orders/{order_id}")
async def order(order_id: int) -> dict[str, object]:
    now = datetime.datetime.now()
    request_id = str(uuid.uuid4())
    sql = reproit.tag_sql("SELECT id, item, price_cents FROM orders WHERE id = %s")
    async with await psycopg.AsyncConnection.connect(os.environ["DATABASE_URL"]) as conn:
        cur = await conn.execute(sql, (order_id,))
        row = await cur.fetchone()
    cache = aioredis.from_url(os.environ["REDIS_URL"], decode_responses=True)
    discount = await cache.get(f"discount:{order_id}")
    await cache.aclose()
    # httpx reads HTTP_PROXY itself (trust_env), so the call goes through the Repro It proxy.
    async with httpx.AsyncClient(trust_env=True) as http:
        rate = (await http.get(os.environ["MOCK_URL"] + "/rates")).json()["rate"]
    total = row[2] * rate  # BUG: price_cents is NULL for some orders
    return {
        "item": row[1],
        "total": total,
        "discount": discount,
        "request_id": request_id,
        "at": now.isoformat(),
    }


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
