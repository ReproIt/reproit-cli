"""E2E Lambda function that serves FastAPI through Mangum."""

import os

import httpx
from fastapi import FastAPI, Request
from mangum import Mangum

import reproit

web = httpx.AsyncClient()
api = FastAPI()


@api.post("/orders/{order_id}")
async def order(order_id: int, request: Request) -> dict[str, float]:
    body = await request.json()
    rate = (await web.get(os.environ["MOCK_URL"] + "/rates")).json()["rate"]
    divisor = body["order_id"] - 7  # BUG: order 7 divides by zero
    return {"total": rate / divisor}


handler = reproit.wrap_lambda(Mangum(api, lifespan="off"), cooldown_secs=0)
