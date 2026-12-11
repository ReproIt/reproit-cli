"""The fixture app of the httpx tests: FastAPI that calls an upstream server
(go-httpbin) with httpx. UPSTREAM_URL names the server, PAY_TOKEN is a
secret, and the quote sends a person's email."""

import os

import httpx
from fastapi import FastAPI

app = FastAPI()
PRICES = {"pen": 150, "mug": 900}
CONTACT = "alice@corp.example"
CLOSED = "http://127.0.0.1:1/"


def _upstream() -> str:
    return os.environ["UPSTREAM_URL"]


@app.get("/health")
async def health():
    return {"ok": True}


@app.get("/quote/{item}")
async def quote(item: str, discount: int = 0):
    headers = {"authorization": f"Bearer {os.environ['PAY_TOKEN']}"}
    sent = {"item": item, "discount": discount, "contact": CONTACT}
    async with httpx.AsyncClient(base_url=_upstream(), timeout=10) as client:
        reply = await client.post("/anything/quote", json=sent, headers=headers)
    reply.raise_for_status()
    echoed = reply.json()["json"]
    base = PRICES[echoed["item"]]
    total = base * 100 // echoed["discount"]  # BUG
    return {"item": item, "total": total}


def _shape(reply: httpx.Response) -> dict:
    """What the app can see of a response, with the type of each part. A
    length of a body is left out: replay gives the masked body."""
    return {
        "type": type(reply).__name__,
        "status": reply.status_code,
        "reason": reply.reason_phrase,
        "version": reply.http_version,
        "content_type": reply.headers.get("content-type"),
        "content_encoding": reply.headers.get("content-encoding"),
        "headers": type(reply.headers).__name__,
        "text": type(reply.text).__name__,
        "encoding": reply.encoding,
        "url": reply.url.path,
        "method": reply.request.method,
        "history": [each.status_code for each in reply.history],
        "elapsed": type(reply.elapsed).__name__,
        "is_error": reply.is_error,
    }


@app.get("/shapes")
async def shapes():
    async with httpx.AsyncClient(base_url=_upstream(), follow_redirects=True) as client:
        gzipped = await client.get("/gzip")
        moved = await client.get("/redirect/2")
        teapot = await client.get("/status/418")
        binary = await client.get("/bytes/16", params={"seed": 7})
        async with client.stream("GET", "/stream-bytes/64", params={"seed": 3}) as streamed:
            chunks = [chunk async for chunk in streamed.aiter_bytes()]
            stream = {"status": streamed.status_code, "hex": b"".join(chunks).hex()}
    return {
        "gzip": {**_shape(gzipped), "gzipped": gzipped.json()["gzipped"]},
        "moved": _shape(moved),
        "teapot": _shape(teapot),
        "binary": {**_shape(binary), "hex": binary.content.hex(), "bytes": len(binary.content)},
        "streamed": stream,
    }


@app.get("/sync-shapes")
def sync_shapes():
    with httpx.Client(base_url=_upstream()) as client:
        reply = client.get("/json")
        headers = {"content-type": "text/plain"}
        sent = client.put(
            "/anything/note", content=b"plain words", params={"n": 3}, headers=headers
        )
    sent_json = sent.json()
    return {
        "json": {**_shape(reply), "keys": sorted(reply.json())},
        "put": {**_shape(sent), "data": sent_json["data"], "args": sent_json["args"]},
        "module": httpx.get(f"{_upstream()}/status/204").status_code,
    }


@app.get("/down")
async def down():
    async with httpx.AsyncClient() as client:
        try:
            await client.get(CLOSED)
        except httpx.ConnectError as error:
            return {"error": type(error).__name__, "port": error.request.url.port}
    return {"error": None}


@app.get("/sync-down")
def sync_down():
    try:
        httpx.get(CLOSED)
    except httpx.TransportError as error:
        return {"error": type(error).__name__, "port": error.request.url.port}
    return {"error": None}


@app.get("/wait")
async def wait():
    limit = None  # NO LIMIT
    async with httpx.AsyncClient(base_url=_upstream(), timeout=httpx.Timeout(limit)) as client:
        try:
            await client.get("/delay/10")
        except httpx.ReadTimeout as error:
            return {"ended": type(error).__name__}
    return {"ended": "answered"}
