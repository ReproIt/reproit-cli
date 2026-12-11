"""The redis-py fixture app: FastAPI with the async client, the sync client,
and their pipelines, against the Redis at REDIS_URL. Each route answers
with the type and value of each reply, so replay with other types gives
another response."""

import asyncio
import json
import os
from contextlib import asynccontextmanager

import redis
import redis.asyncio as aredis
import reproit
from fastapi import FastAPI, Request
from fastapi.responses import JSONResponse

URL = os.environ["REDIS_URL"]
clients: dict = {}
# The first RACERS takes wait in record mode until each has read the stock.
RACERS = 4
race = {"reads": 0, "all_read": None}


@asynccontextmanager
async def lifespan(_app):
    clients["a"] = aredis.from_url(URL)
    clients["text"] = aredis.from_url(URL, decode_responses=True)
    clients["resp3"] = aredis.from_url(URL, protocol=3)
    clients["sync"] = redis.Redis.from_url(URL)
    race["all_read"] = asyncio.Event()
    await clients["a"].ping()
    yield
    for client in ("a", "text", "resp3"):
        await clients[client].aclose()


app = FastAPI(lifespan=lifespan)


def shown(value):
    """The type and value of a reply, in JSON."""
    if isinstance(value, (list, tuple)):
        return [type(value).__name__, [shown(item) for item in value]]
    if isinstance(value, (set, frozenset)):
        return [type(value).__name__, sorted(repr(item) for item in value)]
    if isinstance(value, dict):
        return ["dict", [[repr(key), shown(item)] for key, item in value.items()]]
    return [type(value).__name__, repr(value)]


@app.get("/health")
async def health():
    return {"ok": True}


@app.get("/types")
async def types():
    a, text, resp3 = clients["a"], clients["text"], clients["resp3"]
    await a.delete("t:list", "t:set", "t:zset", "t:hash")
    found = {
        "set": await a.set("t:str", "héllo", ex=60),
        "get": await a.get("t:str"),
        "missing": await a.get("t:none"),
        "incr": await a.incr("t:count"),
        "hset": await a.hset("t:hash", mapping={"b": "2", "a": "1"}),
        "hgetall": await a.hgetall("t:hash"),
        "expire": await a.expire("t:hash", 60),
        "rpush": await a.rpush("t:list", "x", "y"),
        "lrange": await a.lrange("t:list", 0, -1),
        "sadd": await a.sadd("t:set", "p", "q"),
        "smembers": await a.smembers("t:set"),
        "zadd": await a.zadd("t:zset", {"low": 1.5, "high": 2}),
        "zrange": await a.zrange("t:zset", 0, -1, withscores=True),
        "binary": await a.set("t:bin", b"\xff\x00\x01"),
        "getbin": await a.get("t:bin"),
        "text": await text.get("t:str"),
        "texthash": await text.hgetall("t:hash"),
        "resp3hash": await resp3.hgetall("t:hash"),
        "resp3set": await resp3.smembers("t:set"),
        "resp3score": await resp3.zscore("t:zset", "low"),
    }
    return {key: shown(value) for key, value in found.items()}


@app.get("/pipeline")
async def pipeline():
    a = clients["a"]
    async with a.pipeline() as pipe:
        pipe.set("p:k", "v").incr("p:n").hgetall("t:hash").get("p:k").get("p:none")
        done = await pipe.execute()
    async with a.pipeline(transaction=False) as pipe:
        pipe.get("p:k").lrange("t:list", 0, -1).hset("p:k", "f", "v")
        plain = await pipe.execute(raise_on_error=False)
    async with a.pipeline() as pipe:
        await pipe.watch("p:n")
        before = int(await pipe.get("p:n"))
        pipe.multi()
        pipe.set("p:n", before + 10)
        watched = await pipe.execute()
    try:
        async with a.pipeline() as pipe:
            pipe.set("p:k", "w").hget("p:k", "f")
            await pipe.execute()
        refused = None
    except redis.ResponseError as error:
        refused = [type(error).__name__, str(error)]
    return {
        "done": shown(done),
        "plain": shown(plain),
        "watched": shown(watched),
        "refused": refused,
    }


@app.get("/errors")
async def errors():
    a = clients["a"]
    try:
        await a.hget("p:k", "f")
        wrong = None
    except redis.ResponseError as error:
        wrong = [type(error).__name__, str(error)]
    try:
        await a.evalsha("0" * 40, 0)
        script = None
    except redis.exceptions.NoScriptError as error:
        script = [type(error).__name__, str(error)]
    return {"wrong": wrong, "script": script}


@app.get("/sync")
def sync_route():
    client = clients["sync"]
    with client.pipeline() as pipe:
        pipe.set("s:k", "sync").get("s:k").hgetall("t:hash")
        done = pipe.execute()
    return {"get": shown(client.get("s:k")), "incr": shown(client.incr("s:n")), "done": shown(done)}


@app.get("/stock/{item}")
async def stock(item: str):
    count = await clients["a"].get(f"stock:{item}")
    left = int(count)  # BUG
    return {"item": item, "left": left}


@app.post("/products")
async def add_product(request: Request):
    body = await request.json()
    await clients["a"].set(f"product:{body['id']}", json.dumps(body))
    await clients["a"].hset(f"owner:{body['id']}", mapping={"email": body["owner"]})
    return {"id": body["id"]}


@app.get("/products/{pid}/label")
async def label(pid: int):
    product = json.loads(await clients["a"].get(f"product:{pid}"))
    owner = await clients["a"].hgetall(f"owner:{pid}")
    stock = product["stock"]
    return {"label": f"{product['name']}: {stock:.0f} left", "owners": len(owner)}  # LABEL


@app.post("/take")
async def take():
    a = clients["a"]
    left = int(await a.get("lamp:stock") or 0)
    if left < 1:
        return JSONResponse({"error": "sold out"}, status_code=409)
    if reproit.mode() == "record" and race["reads"] < RACERS:
        race["reads"] += 1
        if race["reads"] == RACERS:
            race["all_read"].set()
        await race["all_read"].wait()
    await a.set("lamp:stock", left - 1)  # TAKE
    sold = await a.incr("lamp:sold")
    if sold > 3:
        reproit.fail("sold more lamps than the stock")
    return JSONResponse({"sold": sold}, status_code=201)


# More turns than the default thread pool of asyncio has threads (at most 32).
TURNS = 40
turned: dict = {}


def turn_done(index: int) -> asyncio.Event:
    return turned.setdefault(index, asyncio.Event())


@app.get("/turn/{index}")
async def turn(index: int):
    # In record mode each turn reads after the turn above it, so the
    # recorded order is the reverse of the start order.
    if reproit.mode() == "record" and index + 1 < TURNS:
        await turn_done(index + 1).wait()
    value = await clients["a"].get(f"turn:{index}")
    turn_done(index).set()
    if index == 0:  # TURN
        reproit.fail("the first turn read last")
    return {"index": index, "value": shown(value)}
