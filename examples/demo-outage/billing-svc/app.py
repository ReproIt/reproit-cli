"""billing-svc: makes the invoice for a paid order. It reads the tax rate from Postgres, takes the
next invoice number from Redis, and reads the customer's discount from the Stripe API."""

import os

import reproit

reproit.install()

import httpx  # noqa: E402
import redis.asyncio as aioredis  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402
from pydantic import BaseModel  # noqa: E402

STRIPE_API = os.environ.get("STRIPE_API", "http://127.0.0.1:8103")
app = FastAPI()
app.add_middleware(reproit.ReproItMiddleware)


class InvoiceIn(BaseModel):
    order_id: int
    customer: str
    total_cents: int
    currency: str


@app.post("/invoices")
async def create_invoice(body: InvoiceIn) -> dict[str, object]:
    url = os.environ["DATABASE_URL"]
    async with await reproit.PgAsyncConnection.connect(url) as conn:
        cur = await conn.execute(
            "SELECT rate_bps FROM tax_rates WHERE currency = %s", (body.currency,)
        )
        row = await cur.fetchone()
    rate_bps = row[0] if row else 0
    cache = aioredis.from_url(os.environ["REDIS_URL"], decode_responses=True)
    number = await cache.incr("invoice:seq")
    await cache.aclose()
    async with httpx.AsyncClient(trust_env=True) as http:
        customer = (await http.get(f"{STRIPE_API}/v1/customers/{body.customer}")).json()
    percent_off = customer["discount"]["coupon"]["percent_off"]
    subtotal = body.total_cents * (100 - percent_off) // 100
    return {
        "number": f"INV-{number:05d}",
        "customer": customer["id"],
        "amount_cents": subtotal + subtotal * rate_bps // 10_000,
        "currency": body.currency,
    }


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
