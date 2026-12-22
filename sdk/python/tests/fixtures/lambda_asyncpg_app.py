"""E2E Lambda function on asyncpg, with one connection and loop for the warm container."""

import asyncio
import os
import urllib.request

import asyncpg
import redis.asyncio

import reproit

reproit.instrument_redis()
loop = asyncio.new_event_loop()
state = {}


async def total(order_id: int) -> float:
    if not state:
        state["db"] = await asyncpg.connect(
            os.environ["DATABASE_URL"], connection_class=reproit.AsyncpgConnection
        )
        state["cache"] = redis.asyncio.from_url(os.environ["REDIS_URL"])
    database = state["db"]
    async with database.transaction():
        row = await database.fetchrow("SELECT price_cents FROM orders WHERE id = $1", order_id)
    await database.fetchval("SELECT array_agg(id) FROM orders")
    await state["cache"].get(f"discount:{order_id}")
    with urllib.request.urlopen(os.environ["MOCK_URL"] + "/rates") as response:
        response.read()
    return row["price_cents"] * 1.5  # BUG: price_cents is NULL for some orders


def app(event, context):
    value = loop.run_until_complete(total(int(event["pathParameters"]["id"])))
    return {"statusCode": 200, "body": str(value)}


handler = reproit.wrap_lambda(app, cooldown_secs=0)
