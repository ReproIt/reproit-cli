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

## Needs the CLI

This package needs the `reproit` CLI:

```sh
curl -fsSL https://reproit.com/install.sh | sh
```

## More

Docs, examples, and source: https://github.com/ReproIt/reproit-cli

MIT license.
