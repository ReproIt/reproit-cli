# reproit

Repro It SDK for Python 3.12+: record a failed request and replay it offline.

Start in local dev or staging. Production capture is optional. Repro It redacts known secret patterns. This is not general PII anonymization, so inspect captures before you share them.

## Install

```bash
uv add --python 3.12 reproit   # needs Python 3.12 or later
curl -fsSL https://reproit.com/install.sh | sh   # the reproit CLI
```

If `uv add` cannot resolve `reproit`, set `requires-python = ">=3.12"` in your `pyproject.toml`.

## Quickstart

```python
import os
from contextlib import asynccontextmanager

import reproit

reproit.install()  # before the app imports time, uuid4, or an HTTP client

import asyncpg
import uvicorn
from fastapi import FastAPI


@asynccontextmanager
async def lifespan(app: FastAPI):
    pool = asyncpg.create_pool(
        os.environ["DATABASE_URL"], connection_class=reproit.AsyncpgConnection
    )
    async with pool as app.state.pool:
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)  # last
# ... your routes ...

if __name__ == "__main__":
    uvicorn.run(app, port=int(os.environ.get("PORT", "8000")))  # replay sets PORT
```

```bash
export DATABASE_URL=postgres://...    # your real server
reproit init -- uv run app.py         # once per project
reproit proxy -- uv run app.py        # record
reproit list                          # find the capture <id>
reproit <id>                          # replay offline: still_fails
# fix the bug
reproit <id>                          # replay offline: fixed
reproit keep <id> --name "my-bug"     # keep it as a check
reproit check                         # replay every kept check
```

FastAPI and Starlette: add `ReproItMiddleware` last, after all other `add_middleware` calls. The last one is the outermost, so it also records errors in the other middleware, such as a JSON parsing error.

`reproit init` saves your start command as `[app] command` in `.reproit/config.toml`. You can also edit it there. The `uvicorn` command does not read `PORT`, so start the server from Python as shown. The proxy forwards calls to your real servers and records them. Replay makes no upstream calls.

Without `REPROIT_CONTROL`, which the proxy sets, the SDK does nothing except in-process Lambda capture. See [setup](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#setup) for psycopg 3 and Redis, and [Django](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#django).

## Background jobs

```python
@app.task  # a Celery app. Import current_task from celery.
@reproit.job("invoice", metadata=lambda: {"id": current_task.request.id})
def invoice(order_id): ...


reproit.replay_jobs()  # last line of the tasks module
```

Keep the queue URL in a variable that the proxy does not rewrite, such as `CELERY_BROKER_URL`. See [background jobs](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#background-jobs) for RQ, Dramatiq, and limits.

## AWS Lambda

```bash
uv add 'reproit[serverless]'
```

```python
import reproit

reproit.install()  # before imports that bind time, uuid4, or random functions


def app(event, context): ...


handler = reproit.wrap_lambda(app)  # Mangum(asgi_app) works too
```

Lambda has no proxy, so the SDK records in the function. It redacts, encrypts, and uploads a failed invocation. Set `REPROIT_KEY` and an `ingest`-scoped `REPROIT_API_KEY`.

See [setup, options, replay, and limits](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#aws-lambda-and-vercel-functions).

## Links

- [SDK documentation](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md)
- [Examples](https://github.com/ReproIt/reproit-cli/tree/main/examples)
- [Source](https://github.com/ReproIt/reproit-cli)

MIT license.
