# reproit

Repro It SDK for Python 3.12+: record a failed request and replay it offline.

## Install

```bash
uv add reproit
curl -fsSL https://reproit.com/install.sh | sh   # the reproit CLI
```

## Quickstart

```python
import os
from contextlib import asynccontextmanager

import reproit

reproit.install()  # before the app imports datetime, uuid, or an HTTP client

import asyncpg
from fastapi import FastAPI


@asynccontextmanager
async def lifespan(app: FastAPI):
    pool = asyncpg.create_pool(
        os.environ["DATABASE_URL"], connection_class=reproit.AsyncpgConnection
    )
    async with pool as app.state.pool:
        yield


app = FastAPI(lifespan=lifespan)
app.add_middleware(reproit.ReproItMiddleware)
```

```bash
export DATABASE_URL=postgres://...    # your real server
reproit init -- uvicorn app:app       # once per project
reproit proxy -- uvicorn app:app      # record
reproit list                          # find the capture id
reproit <id>                          # replay offline
```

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

reproit.install()  # before imports that bind datetime or random functions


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
