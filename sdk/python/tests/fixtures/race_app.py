"""Race example for the tests. Each request makes an HTTP call and a query with its own mark, so
that many ops are in flight and the engine lets handlers run before the `start` reply. Every third
request fails. `/permit` says whether the engine allowed it."""

import asyncio
import os

import reproit

reproit.install()

import httpx  # noqa: E402
import uvicorn  # noqa: E402
from fastapi import FastAPI  # noqa: E402

app = FastAPI()
app.add_middleware(reproit.ReproItMiddleware)


@app.get("/r/{n}")
async def race(n: int) -> None:
    dsn = os.environ["DATABASE_URL"]
    async with await reproit.PgAsyncConnection.connect(dsn, autocommit=True) as conn:
        await conn.execute(f"SELECT 'mark{n}', pg_sleep(0.01)")  # type: ignore[arg-type]
    async with httpx.AsyncClient(trust_env=True) as http:
        await http.get(f"{os.environ['MOCK_URL']}/rates/{n}")
    if n % 3 == 0:
        raise RuntimeError(f"boom {n}")


@app.get("/permit")
async def permit() -> None:
    client = reproit.get_client()
    assert client is not None
    permit = client._aconns[asyncio.get_running_loop()].permit
    if permit.stamp({"t": "start"}).get("no_wait") is not True:
        raise RuntimeError("the engine did not allow it")


if __name__ == "__main__":
    uvicorn.run(app, host="127.0.0.1", port=int(os.environ["PORT"]), log_level="warning")
