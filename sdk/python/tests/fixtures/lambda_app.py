"""E2E Lambda function with module level clients, as a warm container keeps them."""

import datetime
import json
import os
import uuid

import httpx
import redis

import reproit

reproit.instrument_redis()
database = reproit.PgConnection.connect(os.environ["DATABASE_URL"])
cache = redis.Redis.from_url(os.environ["REDIS_URL"], decode_responses=True)
web = httpx.Client()


def total(order_id: int, note: str) -> dict[str, object]:
    with database.transaction():
        row = database.execute(
            "SELECT id, item, price_cents FROM orders WHERE id = %s AND item <> %s",
            (order_id, note),
        ).fetchone()
    pipeline = cache.pipeline()
    pipeline.get(f"discount:{order_id}")
    pipeline.set(f"seen:{order_id}", note)
    discount = pipeline.execute()[0]
    rate = web.get(os.environ["MOCK_URL"] + "/rates").json()["rate"]
    value = row[2] * rate  # BUG: price_cents is NULL for some orders
    return {"item": row[1], "total": value, "discount": discount}


def app(event, context):
    if "Records" in event:
        for record in event["Records"]:
            body = json.loads(record["body"])
            total(body["order_id"], body["api_key"])
        return {"batchItemFailures": []}
    order = json.loads(event["body"])
    token = event["headers"]["authorization"].split()[1]
    result = total(order["order_id"], token)
    result["request"] = str(uuid.uuid4())
    result["at"] = datetime.datetime.now().isoformat()
    result["source"] = event["requestContext"]["http"]["sourceIp"]
    result["function"] = context.function_name
    return {"statusCode": 200, "body": json.dumps(result)}


handler = reproit.wrap_lambda(app, cooldown_secs=0)
