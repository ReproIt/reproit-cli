"""The fixture app of the SDK tests: FastAPI with in-memory state."""

import asyncio
import contextvars
import logging
import os
import random
import threading
import time
import uuid
from datetime import datetime

from fastapi import FastAPI
from pydantic import BaseModel

app = FastAPI()
log = logging.getLogger("shop")
PRICES = {"pen": 150, "mug": 900}


class Signup(BaseModel):
    email: str
    name: str


class Stamp(BaseModel):
    at: datetime


@app.get("/health")
async def health():
    return {"ok": True}


@app.get("/work")
async def work():
    # A pydantic model checks that a datetime is an instance of datetime.
    stamp = Stamp(at=datetime.now())
    return {
        "random": random.random(),
        "id": str(uuid.uuid4()),
        "time": time.time(),
        "stamp": stamp.at.isoformat(),
        "home": os.environ.get("SHOP_REGION", "none"),
    }


@app.get("/price/{item}")
async def price(item: str, discount: int = 0):
    base = PRICES[item]
    total = base * 100 // discount  # BUG
    return {"item": item, "total": total}


@app.get("/race")
async def race():
    done = []

    async def after(name: str, delay: float) -> None:
        await asyncio.sleep(delay)
        done.append(name)

    await asyncio.gather(after("slow", 0.05), after("fast", 0.01), after("mid", 0.03))
    return {"order": done}


@app.post("/signup")
async def signup(body: Signup):
    log.warning("signup for %s", body.email)
    return {"welcome": body.name}


@app.get("/slow")
async def slow():
    await asyncio.sleep(30)
    return {"late": True}


def _fail_fast(args) -> None:
    """A failed worker ends the process, after the hooks that were there."""
    _previous_hook(args)
    os._exit(1)


_previous_hook = threading.excepthook
threading.excepthook = _fail_fast


def _rebuild_index() -> None:
    raise RuntimeError("the index is damaged")


@app.post("/reindex")
async def reindex():
    # The worker runs in the context of the request, as `asyncio.to_thread` does.
    worker = threading.Thread(target=contextvars.copy_context().run, args=(_rebuild_index,))
    worker.start()
    await asyncio.sleep(30)
    return {"done": True}
