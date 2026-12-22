# reproit

Repro It SDK for Python 3.12+. It tags each request and database call so a failed request can be replayed offline.

## Install

```sh
uv add reproit
```

## Quickstart (FastAPI and SQLAlchemy async)

```python
import reproit

reproit.install()  # before the app imports datetime, uuid, or an HTTP client

from fastapi import FastAPI
from sqlalchemy.ext.asyncio import create_async_engine

app = FastAPI()
app.add_middleware(reproit.ReproItMiddleware)
engine = create_async_engine(url, connect_args={"connection_class": reproit.AsyncpgConnection})
```

`PgConnection` and `PgAsyncConnection` tag psycopg 3. They need the `psycopg` package. `reproit.instrument_redis()` tags redis-py.

For WSGI apps such as Django, wrap the app: `application = reproit.ReproItWsgiMiddleware(get_wsgi_application())`. For Django Postgres, set `ENGINE` to `reproit.django_db.postgresql` (psycopg 3 only) to tag queries and transactions. Django setup: [docs/sdks.md](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md).

Start the app with the proxy, with your real servers in the environment:

```sh
DATABASE_URL=postgres://... reproit proxy -- uvicorn app:app
```

Without `REPROIT_CONTROL` set, the SDK does nothing.

## Background jobs

```python
@app.task  # Celery. The same order works with a Dramatiq actor or an RQ function.
@reproit.job("invoice", metadata=lambda: {"id": current_task.request.id})
def invoice(order_id): ...


reproit.replay_jobs()  # last line of the tasks module, or just before Worker(...).work()
```

A failed job is captured with its arguments, and `reproit <id>` runs it again with no queue. `wrap_job(name, fn, metadata)` is the function form. A cron script that calls its job directly needs no `replay_jobs()`.

- Keep the queue URL in a variable that `reproit proxy` does not rewrite, such as `CELERY_BROKER_URL`.
- A replay does not go through the queue library, so `current_task` and `self.request` are not set in the job. Read `reproit.job_metadata()` there.
- Arguments must be JSON, or the job runs unrecorded. A Celery task with `bind=True` passes `self`, so put `@reproit.job` on a function that the task calls.

## Needs the CLI

This package needs the `reproit` CLI:

```sh
curl -fsSL https://reproit.com/install.sh | sh
```

## More

Docs, examples, and source: https://github.com/ReproIt/reproit-cli

MIT license.
