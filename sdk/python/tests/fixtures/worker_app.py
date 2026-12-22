"""E2E example worker, in the style of Celery: a loop takes JSON messages from a Redis list and
calls the decorated task. The queue is on `QUEUE_URL`, which `reproit proxy` does not rewrite."""

import json
import logging
import os

import reproit

reproit.install()

import psycopg  # noqa: E402
import redis  # noqa: E402

message: dict[str, str] = {}


@reproit.job("invoice", metadata=lambda: {"message": message["id"]})
def invoice(order_id: int) -> dict[str, object]:
    sql = reproit.tag_sql("SELECT item, price_cents FROM orders WHERE id = %s")
    with psycopg.connect(os.environ["DATABASE_URL"]) as conn:
        item, price_cents = conn.execute(sql, (order_id,)).fetchone()
    cache = redis.Redis.from_url(os.environ["REDIS_URL"], decode_responses=True)
    discount = int(cache.get(f"discount:{order_id}") or 0)
    cache.close()
    total = price_cents - discount  # BUG: price_cents is NULL for some orders
    return {"item": item, "total": total, "message": reproit.job_metadata()["message"]}


reproit.replay_jobs()  # Before the consumer: a replay has no queue to read.


def main() -> None:
    queue = redis.Redis.from_url(os.environ["QUEUE_URL"])
    while True:
        found = queue.blpop(["jobs"])
        body = json.loads(found[1])
        message["id"] = body["id"]
        try:
            invoice(body["order_id"])
        except Exception:
            logging.exception("job %s failed", body["id"])
        queue.rpush("done", body["id"])


if __name__ == "__main__":
    main()
