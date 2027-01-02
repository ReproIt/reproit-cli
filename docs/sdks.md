# SDKs

The shims are thin, pure-language, and MIT licensed. They talk to the local `reproit` proxy. No native code goes into your app, and no driver is patched unless you turn on an auto-tagger.

- `reproit proxy` forwards traffic to your configured backends and records the supported I/O. It is not a passive packet mirror.
- Offline replay answers from the recording and makes no upstream calls (`upstream_sockets: 0`).
- Repro It redacts known secret patterns. This is not general PII anonymization. Inspect captures before you share them. See [redaction](security.md#redaction).

| Language | Package | Inbound | Outbound header | Deterministic values |
|---|---|---|---|---|
| Node.js 24+ | `@reproit/node` | Express, Fastify, Koa, `withReproit` (Next.js, Hono) | `fetch`, `http`, `https` | `Date`, `Math.random`, `crypto.randomUUID`, `crypto.getRandomValues`, `crypto.randomInt`, `env()` |
| Python 3.12+ | `reproit` | ASGI (FastAPI, Starlette), WSGI (Django, Flask) | `httpx`, `requests`, `urllib3`, `urllib`, `http.client` | `time`, `datetime`, `random`, `secrets`, `uuid4`, `uuid7` (Python 3.14), `env()` |
| Rust | `reproit` | Tower layer (Axum) | `OutboundLayer`, `op_header()` | `time::now`, `rand::f64`, `uuid::new_v4`, `env` |
| .NET 8 | `Reproit` | ASP.NET Core middleware | `ReproitHandler` | `ReproitTimeProvider`, `NextDouble`, `NewGuid`, `Env` |
| Go 1.24+ | `github.com/ReproIt/reproit-cli/sdk/go` | `net/http` middleware (chi, gin) | `Transport` | `Now`, `Float64`, `NewUUID`, `Env` |
| Java 17+ | `com.reproit:reproit` | Servlet filter (Spring Boot 3 and 4) | `ReproitHttpClient` | `now`, `currentTimeMillis`, `clock`, `random`, `nextDouble`, `newUuid`, `env` |

[Setup](#setup), [Tested frameworks](#tested-frameworks-orms--http-clients), [Startup and migrations](#startup-and-migrations), [Attribution](#attribution), [Background jobs](#background-jobs), [Hooks](#hooks), [Clock and random values](#clock-and-random-values), [Lambda and Vercel](#aws-lambda-and-vercel-functions), [Workers and Edge](#cloudflare-workers-and-vercel-edge)

## Setup

```bash
npm install @reproit/node      # Node.js
uv add reproit                 # Python 3.12 or later
cargo add reproit              # Rust
dotnet add package Reproit     # .NET
go get github.com/ReproIt/reproit-cli/sdk/go   # Go
```

For Java, add the Maven dependency in [Java](#java).

If `uv add` cannot resolve `reproit`, set `requires-python = ">=3.12"` in your `pyproject.toml`.

```bash
export DATABASE_URL=postgres://... REDIS_URL=redis://...   # your real servers
reproit init -- node server.mjs      # once per project
reproit proxy -- node server.mjs     # record
```

Replace `node server.mjs` with your start command. `reproit init` saves it as `[app] command` in `.reproit/config.toml`, and replay starts the app with it. The app must listen on `PORT`, because replay sets it to a free port. The proxy swaps both URLs for its own ports in the environment of the app.

### Startup and migrations

Replay starts your app with `REPROIT_MODE=replay`. `reproit proxy` sets `REPROIT_MODE=record`. Without `reproit`, the variable is not set.

In replay, the app has no database. Calls that the app made at startup during recording get their recorded replies. A startup call that is not in the recording stops the replay as `diverged` (exit 3) before the request or the job starts. The usual causes are a new migration, other DDL, and a changed warmup query. The output then has this line:

```text
hint: the app made this call at startup, before the replayed request or job began. Run migrations and warmup queries outside app boot, or skip them when REPROIT_MODE=replay
```

Run migrations as a separate deploy step. If the app must run them at boot, skip them in replay:

```js
if (process.env.REPROIT_MODE !== 'replay') await migrate();        // Node.js
```

```python
if os.environ.get("REPROIT_MODE") != "replay":                     # Python
    run_migrations()
```

```rust
if std::env::var("REPROIT_MODE").as_deref() != Ok("replay") {      // Rust
    migrate(&pool).await?;
}
```

```csharp
if (Environment.GetEnvironmentVariable("REPROIT_MODE") != "replay") // .NET
    await db.Database.MigrateAsync();
```

Skip only startup work this way. If request code reads `REPROIT_MODE`, replay does not test the code that production runs.

### Recording counters

- Repeats of the same failure within 60 s are captured once. Change this with `[record] cooldown_secs`. Set it to 0 for load tests.
- When the proxy exits, it prints its health counters as one JSON line on stderr.
- The counters include `captures`, `ops_started`, `suppressed_duplicates`, `dropped_ambiguous`, `dropped_unattributed`, `dropped_too_large`, `dropped_incomplete`, `sink_errors`, and `bad_frames`.

### Express and pg

```bash
npm install @reproit/node express pg
```

```js
import express from 'express';
import pg from 'pg';
import { expressMiddleware, expressErrors, instrumentPg } from '@reproit/node';

instrumentPg(pg); // once, before the first query
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });

const app = express();
app.use(expressMiddleware()); // first, before body parsers
app.get('/orders/:id', async (req, res) => {
  const { rows } = await pool.query('SELECT * FROM orders WHERE id = $1', [req.params.id]);
  res.json(rows[0] ?? null);
});
app.use(expressErrors()); // after the routes, before your own error handlers
app.listen(process.env.PORT || 3000);
```

`expressMiddleware` records each request. `expressErrors` adds the identity of an uncaught error to the capture.

**Order.** Mount `expressMiddleware()` first, before body parsers. Mount `expressErrors()` after the routes and before your own error handlers. A handler before it that ends the response hides the name of the error from the capture.

### Fastify

```bash
npm install @reproit/node fastify pg
```

```js
import Fastify from 'fastify';
import pg from 'pg';
import { fastifyPlugin, instrumentPg } from '@reproit/node';

instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });

const app = Fastify();
await app.register(fastifyPlugin);
app.get('/orders/:id', async (request) => {
  const { rows } = await pool.query('SELECT * FROM orders WHERE id = $1', [request.params.id]);
  return rows[0] ?? null;
});
await app.listen({ port: Number(process.env.PORT || 3000) });
```

The plugin applies to every route of the app. It needs Fastify 5 or later.

It starts the operation in an `onRequest` hook, and Fastify runs hooks in the order in which you add them. Register `fastifyPlugin` before every plugin or hook that queries a database or calls a service in `onRequest`. The plugin reads the request body (up to 4 MiB) before later hooks run, also for a request that a later hook refuses.

### Koa

```bash
npm install @reproit/node koa pg
```

```js
import Koa from 'koa';
import pg from 'pg';
import { instrumentPg, koaMiddleware, koaErrors } from '@reproit/node';

instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });

const app = new Koa();
app.use(koaMiddleware()); // first, before error middleware and body parsers
app.use(async (ctx, next) => {
  try {
    await next();
  } catch (error) {
    ctx.status = error.status ?? 500;
    ctx.body = { error: 'failed' };
  }
});
app.use(koaErrors()); // directly after your own error middleware
app.use(async (ctx) => {
  const { rows } = await pool.query('SELECT * FROM orders WHERE id = $1', [ctx.query.id]);
  ctx.body = rows[0] ?? null;
});
app.listen(process.env.PORT || 3000);
```

`koaMiddleware` records each request. It works with Koa 2 and Koa 3, with `import` and with `require`. It records the error that reaches it, also when your app has its own `ctx.onerror`. It changes no response and no `error` event.

**Errors that your middleware catches.** If an error middleware does not throw the error again, mount `koaErrors()` directly after it. Without it, the capture of a 5xx has no error name, unless the middleware calls `ctx.app.emit('error', error, ctx)`. A 4xx, for example `ctx.throw(404)`, is not a failure.

**Order.** Middleware that you add before `koaMiddleware()` runs outside the operation. The middleware reads the request body (up to 4 MiB) before later middleware runs.

**Limits.**

- Code that runs after the middleware chain runs outside the operation. Examples are a `toJSON` method and the `read` method of a lazy body stream.
- On Koa 3, a body stream that fails before the response head resets the connection. The capture holds status 500 and the error.

### Koa with Sequelize

`instrumentPg(pg)` tags the queries of Sequelize. Sequelize 6 makes `DataTypes.UUIDV4` values from a pool of random bytes that replay cannot repeat. Replay then stops as `diverged` at the insert. Use `crypto.randomUUID` instead:

```js
id: { type: DataTypes.UUID, primaryKey: true, defaultValue: () => crypto.randomUUID() }
```

### Hono

```bash
npm install @reproit/node hono @hono/node-server pg
```

```js
import { serve } from '@hono/node-server';
import { Hono } from 'hono';
import pg from 'pg';
import { honoErrors, instrumentPg, withReproit } from '@reproit/node';

instrumentPg(pg);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });

const app = new Hono();
app.use(honoErrors()); // before the routes
app.get('/orders/:id', async (c) => {
  const { rows } = await pool.query('SELECT * FROM orders WHERE id = $1', [c.req.param('id')]);
  return c.json(rows[0] ?? null);
});
serve({ fetch: withReproit(app.fetch), port: Number(process.env.PORT || 3000) });
```

`withReproit` wraps a Web `Request` to `Response` handler. Hono turns an error into a response itself, so `honoErrors` gives the error to the capture. Without it, the capture has only the status, and replay cannot tell the recorded bug from another 500.

### Next.js

```ts
// next.config.ts
import type { NextConfig } from 'next';

const config: NextConfig = { serverExternalPackages: ['@reproit/node'] };
export default config;
```

```ts
// src/lib/db.ts
import { instrumentPg } from '@reproit/node';
import pg from 'pg';

instrumentPg(pg); // once, before the first query
export const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
```

```ts
// app/api/orders/route.ts
import { withReproit } from '@reproit/node';
import { pool } from '../../../src/lib/db';

export const POST = withReproit(async (request: Request) => {
  const { id } = await request.json();
  const { rows } = await pool.query('SELECT * FROM orders WHERE id = $1', [id]);
  return Response.json(rows[0] ?? null);
});
```

- Wrap each exported route handler.
- `serverExternalPackages` keeps one copy of the SDK. SDK 0.4.8 and earlier need it when `instrumentation.ts` loads the database module. Without it, they drop overlapping failures.
- In a production build, the error frame names a chunk in `.next/server`, not your source file.

### NestJS

Nest answers an error in its own exception filter, so `expressErrors()` as middleware never sees it. Call it in a global filter:

```ts
// reproit.filter.ts
import { type ArgumentsHost, Catch } from '@nestjs/common';
import { BaseExceptionFilter } from '@nestjs/core';
import { expressErrors } from '@reproit/node';

const record = expressErrors();

@Catch()
export class ReproitFilter extends BaseExceptionFilter {
  catch(error: unknown, host: ArgumentsHost) {
    const http = host.switchToHttp();
    record(error, http.getRequest(), http.getResponse(), () => super.catch(error, host));
  }
}
```

```ts
// main.ts
const app = await NestFactory.create(AppModule);
app.use(expressMiddleware()); // before every other app.use()
app.useGlobalFilters(new ReproitFilter(app.getHttpAdapter()));
await replayJobs(); // after create(), before listen() or init()
await app.listen(process.env.PORT || 3000);
```

- This setup is for the Express adapter.
- With TypeORM, call `instrumentPg(pg)` in `main.ts` before `NestFactory.create()`.
- If a filter of your own catches the error first, call `record(...)` in that filter too.

With `@nestjs/bullmq`, register the job in a field of the processor. `NestFactory.create()` then registers it, and `listen()` starts the workers:

```ts
@Processor('payments')
export class PaymentsProcessor extends WorkerHost {
  private readonly charge = withReproitJob('charge', async (order: Order) => { /* ... */ });

  process(job: Job) {
    return this.charge(job.data, { id: job.id });
  }
}
```

In a job replay, `replayJobs()` ends the process before `onModuleInit` runs. Do not open a connection that the job needs in that hook.

### Prisma

Prisma 8 works with `postgres({ contract, pg: pool })` and `instrumentPg(pg)`, where `pool` is a `pg.Pool` of your app. Its session setup and contract signature read replay from any capture. Keep `verifyContractSignature` on.

Prisma 7:

```bash
npm install @reproit/node @prisma/client @prisma/adapter-pg pg
```

```ts
import pg from 'pg';
import { PrismaPg } from '@prisma/adapter-pg';
import { instrumentPg, instrumentPrisma } from '@reproit/node';
import { PrismaClient } from './generated/prisma/client.ts'; // your client output path

instrumentPg(pg); // before the first query
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
export const prisma = instrumentPrisma(new PrismaClient({ adapter: new PrismaPg(pool) }));
```

Prisma 7 needs a driver adapter. The `pg` Pool reaches the proxy through `DATABASE_URL` as plain Postgres. Add the middleware of your framework as shown above.

- Model queries and `$queryRaw` are tagged, recorded, and replayed offline. No TLS or SQL comment setup is needed.
- Without `instrumentPg`, concurrent failing requests are dropped as ambiguous.
- Without `instrumentPrisma`, Prisma merges `findUnique` calls that different requests make in one tick into one query. A capture can then hold rows of another request, and its replay diverges. With it, Prisma merges only the calls of one request while `reproit` runs.
- Prisma 6 with its default Rust engine (no adapter) cannot be tagged, so it records one request at a time.
- Checked with Prisma 7.10.1: 40 parallel requests gave 13 captures, each with only its own queries.

### FastAPI and asyncpg

```bash
uv add reproit fastapi asyncpg uvicorn
```

```python
import os
from contextlib import asynccontextmanager

import reproit

reproit.install()  # before the app imports time, uuid4, or an HTTP client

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
app.add_middleware(reproit.ReproItMiddleware)  # last


@app.get("/orders/{order_id}")
async def order(order_id: int):
    row = await app.state.pool.fetchrow("SELECT * FROM orders WHERE id = $1", order_id)
    return dict(row) if row else None


if __name__ == "__main__":
    import uvicorn

    uvicorn.run(app, host="127.0.0.1", port=int(os.environ.get("PORT", "3000")))
```

Save it as `main.py` and start it with `uv run main.py`. The `uvicorn` command does not read `PORT`, so replay cannot reach an app that `uvicorn main:app` started.

FastAPI apps: add `ReproItMiddleware` last, after all other `add_middleware` calls, so that it wraps the outer JSON parsing errors. Repro It does not record the errors and calls of a middleware that you add later, and it prints a warning at startup when that middleware is your own code.

`ReproItMiddleware` records each request, and `AsyncpgConnection` tags each query. With SQLAlchemy async, pass `connect_args={"connection_class": reproit.AsyncpgConnection}` to `create_async_engine`.

Behind `reproit proxy`, `AsyncpgConnection` names the operation with a message that gets no reply, so the SQL stays the same and the statement cache of asyncpg works. A statement that the cache holds costs one round trip. To another server, it puts the tag in the SQL text, and asyncpg then prepares the statement again for each request.

`PgConnection` and `PgAsyncConnection` tag psycopg 3 and need the `psycopg` package. Without it, `reproit.PgConnection` raises an `AttributeError` that names the package.

### Django

```python
# settings.py
import os
from urllib.parse import parse_qsl, unquote, urlsplit

import reproit

reproit.install()  # at the top

db = urlsplit(os.environ["DATABASE_URL"])
DATABASES = {
    "default": {
        "ENGINE": "reproit.django_db.postgresql",
        "NAME": db.path.lstrip("/"),
        "USER": unquote(db.username or ""),
        "PASSWORD": unquote(db.password or ""),
        "HOST": db.hostname,
        "PORT": db.port or 5432,
        "OPTIONS": dict(parse_qsl(db.query)),  # sslmode and other settings of the URL
    }
}
```

```python
# wsgi.py
import os

import reproit
from django.core.wsgi import get_wsgi_application

os.environ.setdefault("DJANGO_SETTINGS_MODULE", "shop.settings")
application = reproit.ReproItWsgiMiddleware(get_wsgi_application())
```

Serve the app with a threaded server, such as gunicorn `-k gthread`. Read the database address from `DATABASE_URL`, because the proxy rewrites that variable.

- The backend tags ORM queries, `BEGIN`, `COMMIT`, savepoints, and the `DECLARE`, `FETCH`, and `CLOSE` of named cursors. SQL that a connection sends after its operation has ended keeps the tag of that operation. SQL on a connection that no operation has used is unchanged.
- After a database error, Django sends `SELECT 1` when the response closes, to check the connection. The request has ended by then, so the call is not in the capture. `dropped_unattributed` counts it.
- `QuerySet.iterator()` works under load.
- `CONN_MAX_AGE` 0 and 60 both work.
- `OPTIONS["pool"]` works. The pool makes plain psycopg connections, so `BEGIN`, `COMMIT`, and `ROLLBACK` have no tag. A capture then has the `COMMIT` but no `BEGIN` or `ROLLBACK`.
- psycopg2 does not work. The import fails with `ImproperlyConfigured`.
- Checked with Django 6.1.4, psycopg 3.3.10, and gunicorn: 240 requests at 40 in flight gave 26 captures, each with only its own queries.

### Flask, SQLAlchemy, and psycopg2

```python
import os

import reproit

reproit.install()  # before the app imports time, uuid4, or an HTTP client

from flask import Flask
from flask_sqlalchemy import SQLAlchemy

app = Flask(__name__)
app.config["SQLALCHEMY_DATABASE_URI"] = os.environ["DATABASE_URL"].replace("postgres://", "postgresql://", 1)
app.config["SQLALCHEMY_ENGINE_OPTIONS"] = {
    "connect_args": {"connection_factory": reproit.Psycopg2Connection}  # tags each query
}
db = SQLAlchemy(app)
app.wsgi_app = reproit.ReproItWsgiMiddleware(app.wsgi_app)
```

- `Psycopg2Connection` is a `connection_factory`. Use it also with plain `psycopg2.connect` and with `create_engine(url, connect_args=...)`. psycopg2 sends `BEGIN`, `COMMIT`, and `ROLLBACK` itself, so they have no tag.
- Flask answers an error itself. The SDK takes its identity from the signal `got_request_exception`. An `@app.errorhandler(Exception)` stops that signal, and the capture then has no error name.
- A plain `urllib3.PoolManager` reads no proxy variable. While `reproit` runs, the SDK sends its calls through the proxy. A manager with a proxy of its own is not changed.
- An HTTP call through `http.client`, `requests`, or `urllib3` that goes around the proxy prints a warning in record. Replay refuses it with a `ConnectionRefusedError`.

### Axum

`ReproitLayer` needs axum 0.8.

```bash
cargo add reproit axum@0.8 tokio-postgres
cargo add tokio --features macros,rt-multi-thread
```

```rust
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::{Json, Router, routing::get};
use reproit::ReproitLayer;

type Db = Arc<tokio_postgres::Client>;

async fn order(State(pg): State<Db>, Path(id): Path<i32>) -> Json<Option<i32>> {
    let sql = reproit::tag_sql("SELECT total_cents FROM orders WHERE id = $1");
    let row = pg.query_opt(&sql, &[&id]).await.expect("query failed");
    Json(row.map(|r| r.get(0)))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("DATABASE_URL")?;
    let (pg, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
    tokio::spawn(conn);
    let app = Router::new()
        .route("/orders/{id}", get(order))
        .with_state(Arc::new(pg))
        .layer(ReproitLayer::from_env());
    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".into());
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
```

With `sqlx` 0.9, wrap the tagged SQL in `AssertSqlSafe`, because without it `sqlx` takes only a `&'static str`:

```rust
use sqlx::AssertSqlSafe;

const ORDER: &str = "SELECT total_cents FROM orders WHERE id = $1";
let row = sqlx::query(AssertSqlSafe(reproit::tag_sql(ORDER))).bind(id).fetch_optional(&pool).await?;
```

`AssertSqlSafe` turns off only the compile-time check against SQL that is built at run time. It does not check or escape anything. Keep the SQL a constant and pass each value with `.bind()`.

`ReproitLayer::from_env()` does nothing when `REPROIT_CONTROL` is unset. To set the address yourself, use `ReproitLayer::new("127.0.0.1:7410", reproit::Mode::Record)`.

For outbound calls, wrap a Tower client that takes `http::Request` with `reproit::OutboundLayer`. With another client, add the header from `reproit::op_header()`:

```rust
if let Some((name, op_id)) = reproit::op_header() {
    request = request.header(name, op_id); // for example, a reqwest RequestBuilder
}
```

- **`reqwest` 0.13 on macOS and Windows** checks certificates with the system and ignores `SSL_CERT_FILE`. Add the roots yourself, or use `reqwest` 0.12 with the feature `rustls-tls-native-roots`. See [HTTPS interception](security.md#https-interception).
- **Panics.** Put `CatchPanicLayer` outside `ReproitLayer`, so add it after `ReproitLayer`. The capture then has the panic.
- **Threads.** `tokio::spawn` and `spawn_blocking` leave the operation, so calls from there have no tag. The blocking Diesel needs `spawn_blocking`. Use `diesel-async`.

#### SeaORM, Diesel, and SQLx pools

An ORM writes its own SQL, so `tag_sql` cannot reach it. Give the connection to the operation when the pool lends it. `reproit::hold_sql()` returns the statement for that, or `None` without `reproit`.

SeaORM 2, which Loco also uses:

```rust
use sea_orm::sqlx::{AssertSqlSafe, Executor, PgConnection, raw_sql};

async fn hold(conn: &mut PgConnection) -> Result<(), sea_orm::sqlx::Error> {
    if let Some(sql) = reproit::hold_sql() {
        conn.execute(raw_sql(AssertSqlSafe(sql))).await?;
    }
    Ok(())
}

let mut options = ConnectOptions::new(std::env::var("DATABASE_URL")?);
options.map_sqlx_postgres_pool_opts(|pool| {
    pool.after_connect(|conn, _| Box::pin(hold(conn)))
        .before_acquire(|conn, _| Box::pin(async move { hold(conn).await.map(|()| true) }))
});
let db = Database::connect(options).await?;
```

A plain `sqlx::postgres::PgPoolOptions` has the same two hooks. Set both: `sqlx` calls `before_acquire` only for a connection that it already had.

`diesel-async` with `bb8`:

```rust
use diesel_async::pooled_connection::{AsyncDieselConnectionManager, ManagerConfig, RecyclingMethod};
use diesel_async::{AsyncPgConnection, SimpleAsyncConnection};

let mut config = ManagerConfig::<AsyncPgConnection>::default();
config.recycling_method = RecyclingMethod::CustomFunction(Box::new(|conn| {
    let sql = reproit::hold_sql().unwrap_or_else(|| "SELECT 1".to_owned());
    Box::pin(async move { conn.batch_execute(&sql).await })
}));
let manager = AsyncDieselConnectionManager::new_with_config(std::env::var("DATABASE_URL")?, config);
```

- Take the connection in the task of the request, and give it back before the request ends. A task that keeps a connection keeps the operation too.
- `bb8` runs this function each time it lends a connection. Do not turn off `test_on_check_out`.
- This works for Postgres only.

With `tokio-postgres`, send the hold in one round trip with the next statement, on a connection that the operation has for itself. The prepared statement then stays prepared for all operations:

```rust
let hold = reproit::hold_sql().unwrap_or_default();
let params: [&(dyn ToSql + Sync); 1] = [&id];
let (held, row) = tokio::join!(
    biased; // The hold must go out first.
    client.batch_execute(&hold),
    client.query_one(&statement, &params),
);
```

Keep `biased;` (tokio 1.46 or later) and keep the hold first. In the other order, the statement goes to the operation that had the connection before.

### ASP.NET Core and EF Core

```bash
dotnet add package Reproit.EfCore
dotnet add package Npgsql.EntityFrameworkCore.PostgreSQL --version "8.*"
```

```csharp
using Microsoft.EntityFrameworkCore;
using Npgsql;
using ReproitSdk;          // static class Reproit
using ReproitSdk.EfCore;   // Reproit.EfCore package

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddReproit(); // IHttpClientFactory headers and clock

// Npgsql takes no postgres:// URL, and the proxy rewrites URLs, so convert it here.
var url = new Uri(Environment.GetEnvironmentVariable("DATABASE_URL")!);
var user = url.UserInfo.Split(':', 2);
var cs = new NpgsqlConnectionStringBuilder
{
    Host = url.Host,
    Port = url.Port > 0 ? url.Port : 5432,
    Username = Uri.UnescapeDataString(user[0]),
    Password = user.Length > 1 ? Uri.UnescapeDataString(user[1]) : null,
    Database = url.AbsolutePath.TrimStart('/'),
    // Under `reproit`, the app talks plaintext to the local proxy.
    SslMode = Environment.GetEnvironmentVariable("REPROIT_MODE") is null ? SslMode.Prefer : SslMode.Disable,
}.ConnectionString;

builder.Services.AddDbContext<ShopContext>(o =>
    o.UseNpgsql(cs).AddInterceptors(new ReproitCommandInterceptor()));

var app = builder.Build();
app.UseReproit(); // first, before other middleware
app.MapGet("/orders/{id:int}", async (int id, ShopContext db) => await db.Orders.FindAsync(id));
var port = Environment.GetEnvironmentVariable("PORT"); // replay picks a free port
app.Run(port is null ? null : $"http://127.0.0.1:{port}");

class Order { public int Id { get; set; } public int TotalCents { get; set; } }

class ShopContext(DbContextOptions<ShopContext> options) : DbContext(options)
{
    public DbSet<Order> Orders => Set<Order>();
}
```

The interceptor tags each EF Core command. For a raw command, call `Reproit.TagSql` on the SQL text. This also holds for Dapper:

```csharp
var order = await db.QuerySingleOrDefaultAsync<Order>(
    Reproit.TagSql("SELECT * FROM orders WHERE id = @id"), new { id });
```

`AddReproit` covers only the clients of `IHttpClientFactory`. Give a client of your own the handler:

```csharp
var http = new HttpClient(new ReproitHandler(new SocketsHttpHandler()));
```

- `UseExceptionHandler()` answers an error itself. The SDK reads the error from it for a response with status 500 or more.
- Prepared statements (`MaxAutoPrepare`, `PrepareAsync`) replay, also when an earlier request prepared them. A capture that a CLI before v0.5.0 recorded can still fail with a protocol error, so record it again.
- Tag each raw statement. A statement without a tag belongs to a request only when no other request runs at the same time.
- **Limit:** `MaxAutoPrepare` has no effect on a tagged statement while `reproit` runs, because each request sends another SQL text.

#### StackExchange.Redis

```csharp
var redis = await ConnectionMultiplexer.ConnectAsync(Options());
builder.Services.AddReproitLease<IDatabase>(
    shared: _ => redis.GetDatabase(),
    connect: async name => (await ConnectionMultiplexer.ConnectAsync(Options(name))).GetDatabase(),
    command: (db, command, op) => db.ExecuteAsync(command, op),
    close: db => db.Multiplexer.CloseAsync());

app.MapGet("/rate/{id}", async (string id, IDatabase cache) => (string?)await cache.StringGetAsync(id));
```

`Options(string? name = null)` returns your `ConfigurationOptions` with `ClientName = name`. Take `IDatabase` from DI in each handler. While `reproit proxy` records, each request gets its own connection. Otherwise it gets the shared one.

#### JWT bearer tokens

Replay has a redacted token, so `AddJwtBearer` needs a handler that uses `VerifyAuth`:

```csharp
using System.Security.Claims;
using Microsoft.IdentityModel.JsonWebTokens;
using Microsoft.IdentityModel.Tokens;
using ReproitSdk;

class RecordedJwtHandler : JsonWebTokenHandler
{
    public override async Task<TokenValidationResult> ValidateTokenAsync(string token, TokenValidationParameters rules)
    {
        TokenValidationResult? live = null;
        try
        {
            var claims = await Reproit.VerifyAuth(token, async t =>
            {
                live = await base.ValidateTokenAsync(t, rules);
                if (!live.IsValid) throw live.Exception;
                return live.ClaimsIdentity.Claims.Select(c => new[] { c.Type, c.Value }).ToArray();
            });
            return live ?? new TokenValidationResult // replay
            {
                IsValid = true,
                SecurityToken = new JsonWebToken("{}", "{}"), // the recorded token is redacted
                ClaimsIdentity = new ClaimsIdentity(claims.Select(c => new Claim(c[0], c[1])),
                    "Bearer", rules.NameClaimType, rules.RoleClaimType),
            };
        }
        catch (Exception e)
        {
            return new TokenValidationResult { IsValid = false, Exception = e };
        }
    }
}
```

```csharp
builder.Services.AddAuthentication(JwtBearerDefaults.AuthenticationScheme).AddJwtBearer(o =>
{
    o.Authority = "https://login.example.com";
    o.Audience = "shop";
    o.TokenHandlers.Clear();
    o.TokenHandlers.Add(new RecordedJwtHandler { MapInboundClaims = true });
});

app.UseReproit(); // first
app.UseAuthentication();
app.UseAuthorization();
```

With `Authority`, the first request after a start also downloads the signing keys, and its capture holds these calls. Replay does not make them. If the request makes no other call, `reproit` cannot judge a fix and says so. Captures of later requests do not have this limit.

#### SQL Server

```csharp
var cs = Environment.GetEnvironmentVariable("MSSQL_URL")!;
builder.Services.AddDbContext<ShopContext>(o =>
    o.UseSqlServer(cs).AddInterceptors(new ReproitCommandInterceptor()));
```

Set `[env] mssql` to the variable that holds the ADO.NET string or `sqlserver://` URL. The default is `MSSQL_URL`.

- The interceptor tags each command, so EF Core needs no other change.
- A parameterized `SqlCommand` goes out as an `sp_executesql` RPC, and a plain one as a batch. Call `Reproit.TagSql` on the text of a raw `SqlCommand`.
- `BeginTransaction`, `Commit`, and `Rollback` cannot have a tag. The proxy gives a commit to the operation of the last tagged statement in the transaction. Tag every command in a transaction.
- A working app with `SqlClient` and EF Core is in [examples/mssql-dotnet](../examples/mssql-dotnet).
- See the [SQL Server limits](development.md#limits).

### Go

```bash
go get github.com/ReproIt/reproit-cli/sdk/go github.com/ReproIt/reproit-cli/sdk/go/reproitpgx
```

```go
package main

import (
	"context"
	"encoding/json"
	"log"
	"net/http"
	"os"

	"github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/ReproIt/reproit-cli/sdk/go/reproitpgx"
	"github.com/jackc/pgx/v5/pgxpool"
)

func main() {
	config, err := pgxpool.ParseConfig(os.Getenv("DATABASE_URL"))
	if err != nil {
		log.Fatal(err)
	}
	reproitpgx.ConfigurePool(config)
	pool, err := pgxpool.NewWithConfig(context.Background(), config)
	if err != nil {
		log.Fatal(err)
	}
	db := reproitpgx.Wrap(pool) // gives each query to the operation

	mux := http.NewServeMux()
	mux.HandleFunc("GET /orders/{id}", func(w http.ResponseWriter, r *http.Request) {
		var total int
		sql := "SELECT total_cents FROM orders WHERE id = $1"
		if err := db.QueryRow(r.Context(), sql, r.PathValue("id")).Scan(&total); err != nil {
			reproit.SetError(r.Context(), err)
			http.Error(w, "internal error", http.StatusInternalServerError)
			return
		}
		_ = json.NewEncoder(w).Encode(total)
	})

	port := os.Getenv("PORT") // replay picks a free port
	if port == "" {
		port = "3000"
	}
	log.Fatal(http.ListenAndServe("127.0.0.1:"+port, reproit.Middleware(mux)))
}
```

Call `reproitpgx.ConfigurePool` after you set `PrepareConn`, `BeforeAcquire`, `BeforeConnect`, or `ConnConfig.Tracer`. A pool that connects to the Postgres proxy keeps its statement cache, and each statement goes to the operation of its context, with one round trip for a statement in the cache. With `stdlib.OpenDBFromPool`, pass `reproitpgx.OpenOptions()` and put your own options after them. Do not use the raw `PgConn()` methods on a connection that you keep across operations. With `Configure`, or with a pool that does not connect to the proxy, each statement gets a tag, and pgx describes it at each use.

For outbound HTTP, use the transport of the SDK:

```go
client := &http.Client{Transport: reproit.Transport(nil)}
```

Pass the context of the request to each call. For `database/sql`, open the database with `reproit.Open` or `reproit.OpenDB` (Postgres, MySQL, SQL Server). With `sqlx`, wrap that database: `sqlx.NewDb(db, "pgx")`. For go-redis, call `reproitredis.Instrument(client)`. For gRPC, add the `reproitgrpc` interceptors and call `reproitgrpc.Replay(ctx, server)` before `Serve`. A unary call is recorded as a job with the name of the method. chi and gin setup: [sdk/go](../sdk/go/README.md#http-servers).

A background job is `reproit.NewJob(name, handler)`. Call `job.Replay(ctx)` once before the consumer starts, and `job.Run(ctx, payload, meta)` for each message.

#### GORM

```go
config, err := pgx.ParseConfig(os.Getenv("DATABASE_URL"))
reproitpgx.Configure(config)
sqlDB := reproit.OpenDB(stdlib.GetConnector(*config, reproitpgx.OpenOptions()...)) // pgx/v5/stdlib
db, err := gorm.Open(postgres.New(postgres.Config{Conn: sqlDB}), &gorm.Config{})

// In each request:
tx := db.Session(&gorm.Session{Context: ctx, NowFunc: func() time.Time { return reproit.Now(ctx) }})
```

GORM fills `CreatedAt` and `UpdatedAt` from `NowFunc`. Its default is `time.Now`, which does not replay, so each insert would diverge.

#### Echo

```go
e.Use(middleware.Recover(), func(next echo.HandlerFunc) echo.HandlerFunc {
	return func(c *echo.Context) error { // v4: c echo.Context
		defer reproit.ObservePanic(c.Request().Context())
		return next(c)
	}
})
http.ListenAndServe(addr, reproit.Middleware(e))
```

Echo answers a returned error itself. Call `reproit.SetError(c.Request().Context(), err)` in your `HTTPErrorHandler`, so that the capture has the error.

#### Fiber

Fiber runs on `fasthttp`, and the SDK has no adapter for it. `app.Use(adaptor.HTTPMiddleware(reproit.Middleware))` compiles, but it makes no capture, because the middleware ends before the handler runs. To record a Fiber v3 app, serve it with `net/http`, and pass `c.Context()` to each call:

```go
http.ListenAndServe(addr, reproit.Middleware(adaptor.FiberApp(app)))
```

This is not the `fasthttp` server that you run in production. Use it for local development and staging.

#### Go limits

- Only `reproit.Now`, `reproit.Float64`, and `reproit.NewUUID` replay. `time.Now`, `math/rand`, `crypto/rand`, and ID libraries do not.
- A recorded value with a channel, a function, a cycle, NaN, or a non-zero unexported or `json:"-"` field is left out.
- A concurrent write to a map during its record stops the process, as any concurrent map read and write does in Go.
- Streaming gRPC calls, go-redis `MULTI` and blocking commands, `ClusterClient`, `Ring`, compressed Kafka batches, and SQL `BEGIN`, `COMMIT`, and `COPY` are not tagged or not captured.
- On macOS and Windows, an app whose `go.mod` says less than `go 1.27` needs `godebug x509sslcertoverrideplatform=1` for HTTPS interception.

### Java

```xml
<dependency>
  <groupId>com.reproit</groupId>
  <artifactId>reproit</artifactId>
  <version>0.5.2</version>
</dependency>
```

The SDK needs Java 17 or later and has no required dependency. Without `REPROIT_CONTROL` it does nothing.

```java
import com.reproit.jdbc.ReproitDataSource;
import com.reproit.servlet.ReproitFilter;

@Bean
static FilterRegistrationBean<ReproitFilter> reproit() {
    var filter = new FilterRegistrationBean<>(new ReproitFilter());
    filter.setDispatcherTypes(DispatcherType.REQUEST, DispatcherType.ASYNC);
    filter.setOrder(Ordered.HIGHEST_PRECEDENCE); // first, before other filters
    return filter;
}

@Bean
static DataSource dataSource() {
    HikariConfig config = new HikariConfig();
    // Needed only when DATABASE_URL holds a postgres:// URL and no JDBC URL.
    config.setJdbcUrl(ReproitDataSource.jdbcUrl(System.getenv("DATABASE_URL")));
    return new ReproitDataSource(new HikariDataSource(config));   // around the pool
}
```

Spring Boot does not read `PORT`. Set it in `application.properties`, because replay picks a free port:

```properties
server.port=${PORT:8080}
```

A working app is in [examples/java](../examples/java).

An app that holds a JDBC URL gets a JDBC URL in record and in replay. `reproit` takes `jdbc:postgresql:`, `jdbc:mysql:`, `jdbc:mariadb:`, and `jdbc:sqlserver:`. A Spring app names its variable in `.reproit/config.toml`:

```toml
[env]
database = "SPRING_DATASOURCE_URL"   # or mysql = ..., or mssql = ...
```

Spring does not apply its `SPRING_DATASOURCE_*` variables to a `DataSource` bean of your own, so read them in the bean above, in place of the `setJdbcUrl` line:

```java
config.setJdbcUrl(ReproitDataSource.jdbcUrl(System.getenv("SPRING_DATASOURCE_URL")));
config.setUsername(System.getenv("SPRING_DATASOURCE_USERNAME"));
config.setPassword(System.getenv("SPRING_DATASOURCE_PASSWORD"));
```

The URL of a replay holds no login, so give the user and the password apart from the URL, as these variables do. An older `reproit` does not open a capture with a JDBC URL and says `invalid backend_env`.

- **Containers.** The filter is a `jakarta.servlet.Filter` for Tomcat 10.1 and 11, Jetty 12, Undertow, and Spring Boot 3 and 4. Outside Spring, register it for `REQUEST` and `ASYNC`, with async support. Old `javax.servlet` apps (Spring Boot 2, Tomcat 9) are not supported.
- **Spring errors.** The filter reads the exception that Spring Boot puts in the request. For an `@ExceptionHandler` that makes its own response, call `request.setAttribute(ReproitFilter.ERROR_ATTRIBUTE, e)`.
- **Errors in other frameworks.** A framework that answers an exception itself, such as Javalin, hides it from the filter. Set the same attribute in its handler: `config.routes.exception(Exception.class, (e, ctx) -> { ctx.req().setAttribute(ReproitFilter.ERROR_ATTRIBUTE, e); ctx.status(500); })`.
- **JDBC.** Wrap the `DataSource` that your code uses, outside the pool. The SDK tags each statement for the operation that runs it, also a prepared statement that another operation made. Hibernate, jOOQ, and `JdbcTemplate` need no change.

#### Threads

The operation belongs to the thread of the request. For another thread, wrap the task or the executor:

```java
CompletableFuture.supplyAsync(Reproit.wrapSupplier(() -> load(id)), pool);
ExecutorService tasks = Reproit.executorService(pool); // also wrap, wrapCallable, wrapFunction
```

For Spring `@Async`, set the `TaskDecorator` of the executor to `Reproit::wrap`. The common `ForkJoinPool`, parallel streams, and reactive code (WebFlux, Reactor) do not carry the operation. Virtual threads work on Java 21 and later.

#### Outbound calls

```java
HttpClient http = ReproitHttpClient.wrap(ReproitHttp.newBuilder().build());
```

- `ReproitHttp.newBuilder` sets the proxy of `HTTP_PROXY` and trusts `SSL_CERT_FILE`, because the JDK reads neither. `ReproitHttpClient.wrap` adds the operation headers. Use both. With Spring, give the client to `new JdkClientHttpRequestFactory(http)`.
- Another HTTP client must add the headers of `Reproit.outboundHeaders(uri)`, use the proxy, and trust its CA. `ReproitHttp.proxySelector()`, `sslContext()`, and `trustManager()` give the last two. They return null without `reproit`. For OkHttp:

```java
OkHttpClient.Builder builder = new OkHttpClient.Builder().addInterceptor(chain -> {
    Request.Builder request = chain.request().newBuilder();
    Reproit.outboundHeaders(chain.request().url().uri()).forEach(request::header);
    return chain.proceed(request.build());
});
if (ReproitHttp.proxySelector() != null) {
    builder.proxySelector(ReproitHttp.proxySelector());
}
if (ReproitHttp.trustManager() != null) {
    builder.sslSocketFactory(ReproitHttp.sslContext().getSocketFactory(), ReproitHttp.trustManager());
}
```

- The wrapped client does not forward `close` of Java 21. Close the inner client.

| Library | Use |
|---|---|
| Jedis | `ReproitJedis.connection(server, config)`, or `ReproitJedis.factory(server, config)` for `JedisPooled` |
| Lettuce | `ReproitRedisClient.create(uri)`, for the sync and async APIs |
| gRPC | `ReproitClientInterceptor`, `ReproitServerInterceptor`, `ReproitGrpc.register(services)`, `ReproitGrpc.proxyDetector()` |
| Kafka | `interceptor.classes=com.reproit.kafka.ReproitProducerInterceptor` |
| RabbitMQ | `channel.basicPublish(x, key, ReproitRabbit.tag(properties), body)` |

#### Jobs and hooks

```java
var charge = Reproit.job("charge", Order.class, (order, metadata) -> pay(order));
charge.replay();               // or Reproit.replayJobs(), before the consumer starts
charge.run(order, Map.of("id", id));
```

`Reproit.recordValue(name, Flags.class, () -> loadFlags())`, `Reproit.verifyAuth(token, Claims.class, t -> verify(t))`, `Reproit.assertCondition(ok, reason)`, `Reproit.unreachable(reason)`, `Reproit.captureNow(reason)`, and `Reproit.runOp` work as in the other SDKs. Use `TypeRef` for a generic type. A record is copied through its accessors, and a plain class through its fields.

#### Clock and random values

Only these are recorded and replayed: `Reproit.now()`, `Reproit.currentTimeMillis()`, `Reproit.clock()`, `Reproit.newUuid()`, `Reproit.nextDouble()`, `Reproit.random()`, and `Reproit.env(name)`. There is no bytecode agent. `Instant.now()`, `System.currentTimeMillis()`, `UUID.randomUUID()`, `Math.random()`, `new Random()`, and timestamps that a library makes stay real. Give `Reproit.clock()` to code that takes a `java.time.Clock`.

#### Java limits

- **Request bodies.** The filter takes up to 4 MiB before the handler. It takes only the bytes that are there, and it stops after 250 ms with nothing new or 2 s in all. The request then runs, and it has no capture. At most 8 requests at a time wait for a body that is not all there, because a wait holds a request thread of the server. A request over that limit runs at once and has no capture. Multipart bodies and larger bodies have no capture either. A request with `Expect: 100-continue` has no capture, so the handler can still refuse it.
- **Chunked bodies on old Tomcat.** Tomcat before 10.1.35 and 11.0.3 can fail a good chunked upload after a read with no wait. On these versions a request with no `Content-Length` has no capture.
- **SQL Server URLs.** A missing `encrypt` counts as off, as in an ADO.NET string, although the JDBC driver turns it on by default. Write `encrypt=true` for a server that needs TLS.
- **SQL Server.** `sp_prepare`, cursor calls, and several calls in one message are not recorded, and `reproit proxy` prints a warning. The exact batch `SELECT 1` counts as the check of a connection pool: a fix that only adds or removes it does not diverge.
- **JDBC.** `ResultSet.getStatement()` returns the statement of the driver, so a run through it has no new tag.
- **gRPC.** Only unary server calls are recorded. Streaming calls pass through.
- **Lettuce.** Pub/sub, cluster, and sentinel connections are not tagged.
- **Not tested with the proxy.** Kafka and RabbitMQ (only their headers), gRPC, HTTPS upstreams, and Lettuce (only its wire form). The Redis proxy was tested with Jedis.

### Limits

- HTTPS through the proxy needs the dev CA.
- .NET on macOS ignores `SSL_CERT_FILE`, and Rust `reqwest` can ignore it. See [HTTPS interception](security.md#https-interception).
- A capture is dropped when the proxy stops recording a connection that the request uses (for example a compressed Kafka batch or MongoDB `OP_COMPRESSED`). The proxy prints a warning and counts `dropped_incomplete`.
- A capture is also dropped, and counted in the same way, when a call of the request got no whole reply: the dependency hung, or the app timed out or stopped reading. Replay could not give that call a reply.
- Full apps for each language are in [examples/](../examples).

## Tested Frameworks, ORMs & HTTP Clients

Each row is one app with a database read, a transaction, an HTTPS call, planted secrets, and a bug. For each app, the test records a failed request, also among 8 overlapping requests, and stops every server. Then `reproit <id>` gives `still_fails`, and `fixed` after the fix, with `upstream_sockets: 0`. `reproit keep` and `reproit check` pass, and no planted secret is in the output.

All rows use Postgres. "Setup" is the code that you add besides the middleware of the framework.

| Language | Framework | Database | HTTP client | Setup | Result |
|---|---|---|---|---|---|
| Node.js | Express 5.3 | Prisma 7.10 (`@prisma/adapter-pg`) | axios 1.23 | `instrumentPg`, `instrumentPrisma` | Works |
| Node.js | Fastify 5.12 | Drizzle 0.45 (`pg`) | undici 8.14 | `instrumentPg` | Works |
| Node.js | NestJS 12.7 (Express) | TypeORM 1.1 | `@nestjs/axios` 12.0 | `instrumentPg`, an exception filter | Works |
| Node.js | Hono 5.0 | Kysely 0.29 | `fetch` | `instrumentPg`, `honoErrors` | Works |
| Node.js | Koa 3.3, Next.js 16.5 | `pg` 8.23 | `fetch` | `instrumentPg` | Works |
| Python | FastAPI 0.170 | SQLAlchemy 2.1 async (asyncpg) | httpx 0.29 | `AsyncpgConnection` | Works |
| Python | Django 5.2 | Django ORM (psycopg 3) | requests 2.34 | `reproit.django_db.postgresql` | Works |
| Python | Flask 3.1 | SQLAlchemy 2.1 (psycopg2) | urllib3 2.8 | `Psycopg2Connection` | Works |
| Go | Gin 1.13 | GORM 1.31 (pgx) | `net/http` | `reproit.OpenDB`, `Transport`, `NowFunc` | Works |
| Go | Echo 5.5 | pgxpool 5.14 | resty 2.17 | `reproitpgx.Wrap`, `Transport` | Works |
| Go | Chi 5.5 | sqlx 1.4 (`database/sql`, pgx) | `net/http` | `reproit.Open`, `Transport` | Works |
| Go | Fiber 3.8 on `net/http` (`adaptor.FiberApp`) | pgxpool 5.14 | `net/http` | `reproitpgx.Wrap`, `Transport` | Works |
| Go | Fiber 3.8 on `fasthttp` | | | | **Not supported**: no capture |
| Java | Spring Boot 3.5 | Spring Data JPA (Hibernate 6.6) | `RestClient` | `ReproitDataSource`, `ReproitHttpClient` | Works |
| Java | Spring Boot 3.5 | `JdbcClient` | `java.net.http` | `ReproitDataSource`, `ReproitHttpClient` | Works |
| Java | Javalin 7.3 | Hibernate 7.4 | OkHttp 5.5 | `ReproitDataSource`, an interceptor, `trustManager()`, an exception handler | Works |
| Rust | Axum 0.8 | SeaORM 2.0 | reqwest 0.13 | `hold_sql`, `op_header`, the CA on macOS and Windows | Works |
| Rust | Axum 0.8 | Diesel 2.4 (diesel-async, bb8) | reqwest 0.12 | `hold_sql`, `op_header` | Works |
| Rust | Actix Web 4.25 | | | | **Not supported**: no capture |
| .NET 8 | ASP.NET Core controllers | EF Core 8 (Npgsql) | `IHttpClientFactory` | `ReproitCommandInterceptor` | Works |
| .NET 8 | ASP.NET Core Minimal API | Dapper 2.1 (Npgsql) | `HttpClient` | `TagSql` on each statement, `ReproitHandler` | Works |

**Not supported in v0.5.0**

- **Fiber on `fasthttp`.** The SDK has no `fasthttp` adapter. The app works as before under `reproit proxy`, but it makes no capture. See [Fiber](#fiber) for the form on `net/http`.
- **Actix Web.** `ReproitLayer` is a Tower layer, and Actix does not use Tower. The app works as before under `reproit proxy`, but it makes no capture.

**Not tested.** jOOQ, Quarkus, Loco, and Goravel have no app of their own here. Loco uses Axum and SeaORM, and Goravel can use Gin and GORM. The .NET apps ran only on Linux.

## Attribution

```js
import { tagSql } from '@reproit/node';

await pool.query(tagSql('SELECT * FROM orders WHERE id = $1'), [id]);
```

When requests overlap, each database and cache call must carry the op ID of its request. Tag calls by hand, or turn on an auto-tagger.

| Case | Result |
|---|---|
| Untagged call, one request in flight and no ignored one | The call goes to that request |
| Untagged call, several requests in flight (also one of `ignore_paths`) | All become ambiguous: no capture, counted in `dropped_ambiguous` |

`reproit proxy` and `reproit list` warn about ambiguous drops and name the protocol.

When every call of the app has a tag, the engine lets the SDKs run a handler before the engine answers its `start`. This saves one loopback round trip for each request and needs no code change. The first call without a tag turns it off until the app starts again. See [the protocol](protocol.md#handlers-that-do-not-wait).

| Protocol | Manual tag |
|---|---|
| Postgres, MySQL, SQL Server | `tagSql` / `tag_sql` / `TagSql` prefixes `/*reproit:<op>*/` |
| SQL Server (also) | `/* reproit:op=<op> */` |
| MongoDB | The command `comment`: `"reproit:<op>"` or `tagSql("")` |
| NATS, AMQP, Kafka | A message header `reproit-op` or `x-reproit-op` with the op ID or `tagSql("")`. The proxy leaves the header in the message |

### Auto-taggers

Turn one on once at startup, before the first query. Install the drivers that your app imports:

```bash
npm install @reproit/node pg redis   # or ioredis
```

```js
import * as redis from 'redis'; // or: import Redis from 'ioredis'
import pg from 'pg';
import { instrumentPg, instrumentRedis } from '@reproit/node';

instrumentPg(pg);
instrumentRedis(redis); // with ioredis: instrumentRedis(Redis)
```

| Language | Postgres | Redis |
|---|---|---|
| Node.js | `instrumentPg(pg)` | `instrumentRedis(...)` |
| Python | `PgConnection`, `PgAsyncConnection`, `AsyncpgConnection`, `Psycopg2Connection` | `reproit.instrument_redis()` |
| .NET | `ReproitCommandInterceptor` (EF Core) | `AddReproitLease` (StackExchange.Redis) |
| Rust | `hold_sql` in the hooks of the pool, or `tag_sql` | Manual only |
| Go | `reproit.Open`, `reproitpgx.Wrap` | `reproitredis.Instrument` |
| Java | `ReproitDataSource` | `ReproitJedis`, `ReproitRedisClient` (Lettuce) |

| Tagger | Covers |
|---|---|
| `instrumentPg` | Pools, clients, `pg.Query`, `pg-cursor`, `pg-query-stream`, Drizzle, TypeORM, Kysely, Sequelize, `@prisma/adapter-pg` |
| `instrumentRedis` | ioredis, and node-redis 6.4 or later (also `createClientPool`) |
| `PgConnection`, `PgAsyncConnection` | psycopg 3, also the `reset=` callback of `psycopg_pool` |
| `AsyncpgConnection` | Pass it as `connection_class=` |
| `Psycopg2Connection` | Pass it as `connection_factory=` |
| `instrument_redis` | redis-py, sync and asyncio |

### Attribution limits

- Named `pg` statements run unnamed while `reproit proxy` records, because the tag changes with every operation. Postgres then parses the statement again on each call.
- Rust: `tag_sql` cannot reach the `BEGIN`, `COMMIT`, `ROLLBACK`, and savepoints that `sqlx` and `tokio-postgres` write themselves. The proxy gives a commit or a savepoint to the operation of the last tagged statement on that connection. Tag every query in a transaction, or use `hold_sql`.
- SQLAlchemy with psycopg: a `stream()` query does not replay, because SQLAlchemy names its cursor after a memory address. Use asyncpg for these queries.
- Redis taggers send `REPROIT.OP <op>` before each command. The proxy answers it and never forwards it.
- Not tagged: pipelines, `MULTI`, pub/sub, and ioredis commands sent before `ready`.
- StackExchange.Redis (.NET) mixes the commands of all requests on one connection. Use `AddReproitLease`, else overlapping captures are dropped and counted in `dropped_ambiguous`.
- `AddReproitLease` covers only the `IDatabase` that a request or job gets from its DI scope. Calls through `IConnectionMultiplexer` or a singleton stay untagged.
- Do not rely on the order of fire-and-forget commands across requests while `reproit proxy` records, because each request has its own connection.
- A Redis call that starts after its request ended is recorded for no request. Failures in flight at that moment are not captured (`dropped_incomplete`).
- At most `maxConnections` (256) operations have their own connection. More use the shared one, untagged, and the SDK logs a warning.
- An operation does not wait for the reply to its hold. So `command` must put the command on the connection before it returns its task, as `ExecuteAsync` of StackExchange.Redis does. Do not await anything before it.
- The SDK opens connections before operations need them. In the first burst after the app starts, some operations can use the shared one, and a failure at that moment can have no capture.
- StackExchange.Redis needs no `CommandMap` change. Its handshake and its own `__Booksleeve_MasterChanged` subscription replay offline.
- A subscription of the app (`SUBSCRIBE`, `PSUBSCRIBE`) is not recorded, and replay stops there as `diverged`.

## Background jobs

A queue worker or a cron script is recorded like a request. Register the handler, call the replay function, then start the consumer.

```bash
npm install @reproit/node bullmq
```

```js
import { Worker } from 'bullmq';
import { withReproitJob, replayJobs } from '@reproit/node';

const charge = withReproitJob('charge', async (order, metadata) => { /* ... */ });
await replayJobs(); // before the consumer starts
new Worker('payments', (job) => charge(job.data, { id: job.id }),
  { connection: { url: process.env.QUEUE_URL } });
```

```python
import os

import reproit

reproit.install()

from celery import Celery, current_task

app = Celery("tasks", broker=os.environ["CELERY_BROKER_URL"])


@app.task
@reproit.job("charge", metadata=lambda: {"id": current_task.request.id})
def charge(order_id): ...


reproit.replay_jobs()  # last line of the tasks module
```

```rust
let charge = reproit::job("charge", |order: Order, meta: reproit::JobMeta| async move {
    charge_order(order, meta).await // returns Result<impl Serialize, impl Display>
});
charge.replay().await; // once per job, before the consumer loop
charge.run(order, [("id", message_id)]).await?; // in the consumer loop
```

```csharp
using ReproitSdk;

ReproitJob.Register<Order, Receipt>("charge", async (order, metadata) => await Charge(order));
await ReproitJob.ReplayAsync(); // before app.Run() or the consumer loop
await ReproitJob.RunAsync("charge", order, new Dictionary<string, string> { ["id"] = messageId });
```

A capture holds the job name, payload, metadata, result, and every database, cache, HTTP, and broker call of the job.

| Topic | Rule |
|---|---|
| Replay | `reproit <id>` starts `[app] command`. The replay function runs the recorded job once, with no queue, and exits. In all other cases it does nothing |
| Missing replay call | `reproit` says that the job never ran (exit 2) |
| Cron script | A script that calls its job at once does not need the replay function |
| Errors | They reach the queue unchanged, so it retries as before. Each attempt is one job |
| Concurrent jobs | They need the tags in [Attribution](#attribution), as requests do |
| Results | With `[record] sample_success_cooldown_secs`, one passing job per name is kept with its return value as JSON. `reproit check` then reports a changed value or a missing write |
| No registration | `runOp(name, payload, fn)` runs a job with no registration and no metadata |

### Queue connection

Give the queue its own variable, such as `QUEUE_URL` or `CELERY_BROKER_URL`, and point it at the real server. `reproit proxy` does not rewrite it, so jobs reach the real queue. In replay, the variable points at a local stand-in, whatever its name is. The real queue can be stopped.

Replay also finds the queue in `.env` and `.env.*` in the project root, and in pairs such as `REDIS_HOST` and `REDIS_PORT`. Set both variables of a pair.

A loader that overrides set variables (`override: true`, `load_dotenv(override=True)`) does not reach a live server from these files in Node or Python. See [`.env` files in replay](protocol.md#env-files-in-replay).

**Limit:** replay cannot replace an address that is only in the code, in another config file, or in a `.env` file outside the project root. It also cannot stop an override loader in another runtime, such as `dotenvy::dotenv_override` in Rust or DotNetEnv in .NET, which overrides by default. In these apps, load `.env` without override when `REPROIT_MODE` is `replay`. The exception is a Celery broker in the code: replay sets `CELERY_BROKER_URL`, which Celery reads first.

If the queue shares `REDIS_URL` with the app, the polling of the consumer makes concurrent jobs ambiguous. BullMQ with 5 jobs at once kept 10 of 10 failures with its own variable and 4 of 10 with a shared one.

### Web app and worker in one project

Record each process with its own `reproit proxy`:

```bash
reproit proxy -- node web.mjs
reproit proxy -- node worker.mjs
```

Both read the same `.reproit/config.toml`. To run them at the same time on one host, set each address in `[proxy]` to port 0, such as `control = "127.0.0.1:0"`. Each process then gets free ports.

`[app] command` starts the web app, and it also replays the jobs of the worker. Put the job functions in a module that both import. In the web app, call the replay function before the server starts:

```js
import './jobs.mjs'; // calls withReproitJob
await replayJobs();
app.listen(process.env.PORT);
```

### Requests that add a job

A request that calls Celery `task.delay()` or BullMQ `queue.add()` needs no more setup. In replay, the stand-in accepts the message, and the output says how many it took:

```text
QUEUE: a local stand-in took 1 message, and nothing went to the real queue (QUEUE_URL). Replay does not compare messages
```

- No worker gets the message. Replay the job from its own capture.
- A job ID that BullMQ makes differs in replay. Pass `jobId` if the ID goes into the response or a later call.
- Reads such as `AsyncResult.state` or `getJobCounts()` have no recorded reply. They get an error, and replay never says `fixed`.
- To record a Redis that the app reads, name its variable in `[env] redis`.

### Celery, RQ, and Dramatiq

- Replay does not go through Celery, so `current_task` and `self.request` are not set. Read `reproit.job_metadata()` in the task.
- A `bind=True` task passes `self`, which is not JSON, so it runs unrecorded. Put `@reproit.job` on a function that the task calls.
- With Dramatiq, put the decorator under `@dramatiq.actor`. With RQ, put it on the RQ function.
- `rq worker` imports a task only when a message arrives. Use a worker script that imports the tasks, calls `reproit.replay_jobs()`, and then `Worker(...).work()`.
- `wrap_job(name, fn, metadata)` is the function form of the decorator.

### Job limits

- Secrets in the payload and metadata are redacted.
- The payload and metadata together are at most 4 MiB.
- A payload, or the arguments of a Python job, must be JSON. If not, the job runs unrecorded.
- Do not run a job inside a request handler. Two operations are then in flight, so untagged calls make both ambiguous.
- Checked with Celery 5.7 (solo and prefork), RQ, Dramatiq, and BullMQ 6.9.

## Hooks

```js
import { verifyAuth, recordValue, assert, captureNow } from '@reproit/node';

const user = await verifyAuth(token, (t) => verifyJwt(t));  // records the claims only
const flags = recordValue('flags', () => loadFlags());      // records an in-memory read
assert(order.total >= 0, 'negative total');                 // captures when false
captureNow('stale price served');                           // captures even on a 2xx
```

| Hook | Node.js | Python | Rust | .NET | Go | Java |
|---|---|---|---|---|---|---|
| Auth | `verifyAuth(t, fn)` | `verify_auth(t, fn)` | `verify_auth(t, fn)` | `Reproit.VerifyAuth(t, fn)` | `VerifyAuth(ctx, t, fn)` | `Reproit.verifyAuth(t, type, fn)` |
| Value | `recordValue(name, fn)` | `record_value(name, fn)` | `record_value(name, fn)` | `Reproit.RecordValue(name, fn)` | `RecordValue(ctx, name, fn)` | `Reproit.recordValue(name, type, fn)` |
| Job | `withReproitJob`, `runJob`, `replayJobs`, `runOp` | `job`, `wrap_job`, `replay_jobs`, `run_op`, `run_op_async` | `job`, `run_op` | `ReproitJob`, `Reproit.RunOp` | `NewJob`, `RunOp` | `Reproit.job`, `Reproit.replayJobs`, `Reproit.runOp` |
| Forced capture | `captureNow(reason)` | `capture_now` | `capture_now` | `Reproit.CaptureNow` | `CaptureNow(ctx, reason)` | `Reproit.captureNow(reason)` |
| Assertions | `assert`, `unreachable` | `assert_invariant`, `unreachable` | `assert`, `unreachable` | `Reproit.Assert`, `Reproit.Unreachable` | `Assert`, `Unreachable` | `Reproit.assertCondition`, `Reproit.unreachable` |

| Hook | Behavior |
|---|---|
| Auth | Records only the returned claims (`null` on failure) and replays them without the signing key |
| Value | Records in-memory reads (caches, feature flags) in order. Replay returns them in order, then falls back to live |
| Job | See [Background jobs](#background-jobs) |
| Forced capture | Captures a silent failure, even on a `2xx`. Replay gives `still_fails` while the op still calls it |
| Assertions | Call `captureNow` when false (`unreachable` always). They never throw |

The Go functions are in the package `reproit`, and each one except `NewJob` takes the context of the request first. In Java, `type` is a `Class` or a `TypeRef`.

- **Auth:** redaction turns tokens into `tok_<16 hex>` placeholders, which fail real verification. Without `verifyAuth`, a 401 or 403 on replay makes `reproit` refuse a verdict (exit 2).
- **Auth in Rust:** `verify_auth` returns `Result<T, AuthError<E>>`. The claims must be `Serialize + DeserializeOwned`.
- **Auth claims:** return plain JSON data. Claims with no exact JSON form (a cycle, or a `datetime` or a custom object in Python) are recorded as `null`, and replay then treats the check as failed. The live request is not affected.
- **Async in .NET:** the function can return `Task<T>`. A `ValueTask<T>` is recorded as `null`, because it can be read only once.
- **Value:** override a recorded value with [`--value`](verification.md#feature-flags---value).
- **Value limits:** a value or claims nested deeper than 100 levels are not recorded.
- **Values in Rust:** the SDK runs your `Serialize` to copy a value. If it fails or panics, or the value is too deep, your app gets the value unchanged, the SDK prints a warning (at most one in 10 seconds), and the capture marks that read. Replay then calls `f` for it, and prints why. A replay that would report `fixed` then gives an error. A success check still compares the response. Give the value with `--value` to replay without this. A panic still goes to your panic hook. With `panic = "abort"` no panic can be caught, so a `Serialize` that panics ends the process.
- **Forced capture:** call it before the response ends or the job returns, because the outcome is sent then.

## Clock and random values

This section is about Node.js and Python. In Rust and .NET, only the functions in the first table are recorded.

Record gives your app the real clock and real random bytes, and keeps a copy. Replay gives the copy back.

| | Recorded and replayed | Always real |
|---|---|---|
| Node.js | `Date.now()`, `new Date()`, `Date()`, `Math.random`, `crypto.randomUUID`, `crypto.getRandomValues`, `crypto.randomInt` | `crypto.randomBytes`, `randomFill`, `randomFillSync`, `generateKey` |
| Python | `time.time`, `time.time_ns`, `datetime.now`, `datetime.utcnow`, `random`, `uuid.uuid4`, `uuid.uuid7`, and `token_bytes`, `token_hex`, `token_urlsafe`, `randbelow`, `choice`, `randbits` of `secrets` | `os.urandom`, `random.SystemRandom`, `uuid.uuid1` |

**TLS and logins are never touched.** Database drivers make the nonce of a SCRAM-SHA-256 login from random bytes. A login can occur inside a request in record and not in replay, or the reverse.

- TLS takes its random bytes from OpenSSL, below the hooks.
- The functions in the last column stay real, because drivers and session libraries use them for nonces.
- `pg` uses `getRandomValues` and `asyncpg` uses `secrets.token_bytes` for the nonce. The hooks see that a driver calls, give it the real function, and record nothing.
- Each size of request has its own queue. Thus a request of another size shifts no value.
- The operation IDs of the SDK come from the real source.

**Loggers and drivers keep the real clock.** One more log line or a new connection in replay does not shift the clock of your app.

| Runtime | Packages |
|---|---|
| Node.js | `pg`, `pg-pool`, `pg-protocol`, `pg-cursor`, `pg-query-stream`, `postgres`, `mysql`, `mysql2`, `mongodb`, `redis`, `@redis/*`, `ioredis`, `tedious`, `mssql`, `tarn`, `sequelize-pool`, `kafkajs`, `pino`, `winston`, `logform`, `bunyan`, `log4js`, `debug`, `morgan`, and Node.js itself |
| Python | `logging`, `sqlalchemy.pool`, `sqlalchemy.dialects`, `asyncpg`, `psycopg`, `psycopg_pool`, `pymysql`, `pymongo`, `redis` |

A capture of SDK 0.4.8 or earlier holds the clock reads of these packages, and replay still gives them back.

### ID packages

Some packages fill a pool of random bytes and use it for many requests. The recorded process had a part of its pool left, and replay starts a new process, so the IDs differ. Read such an ID through `recordValue`:

```js
const id = recordValue('order-id', () => nanoid());
```

| Package | Replays without `recordValue` |
|---|---|
| `uuid` 14 `v4`, `ulid` 3 | Yes |
| `uuid` 14 `v7` | Yes, except when an earlier request made an ID in the same millisecond |
| `uuid` 9 and 11 `v4` | Only when the SDK middleware is created before the app imports `uuid` |
| `uuid` 9 and 11 other versions, `nanoid` 3 and 5, `@paralleldrive/cuid2` 3 | No |

### Limits of random values

- A request for more than 4096 bytes is not recorded. One operation records at most 1 MiB of random bytes.
- **Python imports:** call `reproit.install()` before `from secrets import token_hex`.
- **Python callbacks:** the function that calls `secrets` must name it. `default_factory=secrets.token_hex` and a call from an event loop callback outside a task stay real. Use `default_factory=lambda: secrets.token_hex()`.
- **Bundled Node.js apps:** a bundle has no package names, so drivers and loggers in it count as app code. Logins still work, because record gives real bytes. In replay, a new connection can shift the clock and the 18-byte queue. Keep `pg` and your logger external to the bundle.
- The capture holds the random bytes that a hook recorded. See [what stays exact](security.md#what-stays-exact-inside-the-encrypted-capture).

## AWS Lambda and Vercel Functions

These functions have no place for the `reproit proxy` sidecar, so the SDK records in process. It writes the same sealed capture as the CLI and uploads it to Repro It Cloud.

| Runtime | Requirement |
|---|---|
| Node.js | 24 or later (`nodejs24.x` on Lambda, the Node.js 24 setting on Vercel). The Lambda runtimes for Node.js 20 and 22 are not supported |
| Python | 3.12 or later |

### Lambda with Node.js

```bash
npm install @reproit/node pg ioredis
```

```ts
import pg from 'pg';
import Redis from 'ioredis';
import { instrumentPg, instrumentRedis, withLambda } from '@reproit/node/serverless';

instrumentPg(pg);       // before the first connection
instrumentRedis(Redis); // or the `redis` module (node-redis 6.4 or later)
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });
const redis = new Redis(process.env.REDIS_URL);

export const handler = withLambda(async (event, context) => {
  const id = JSON.parse(event.body).id;
  const cached = await redis.get(`order:${id}`);
  if (cached) return { statusCode: 200, body: cached };
  const { rows } = await pool.query('SELECT * FROM orders WHERE id = $1', [id]);
  return { statusCode: 200, body: JSON.stringify(rows[0]) };
}, { service: 'shop' });
```

`withLambda` returns the result or the error of your handler unchanged.

### Vercel with Node.js

```ts
import { withVercel } from '@reproit/node/serverless';

// Web signature, also Next.js route handlers
export const POST = withVercel(async (request) => Response.json(await price(request)));
```

```ts
import { withVercel } from '@reproit/node/serverless';

// (req, res) signature
export default withVercel(async (req, res) => { res.status(200).json(await price(req)); });
```

Wrap each exported handler. Both signatures work.

### Lambda with Python

```bash
uv add 'reproit[serverless]' 'psycopg[binary]' redis
```

`reproit.PgConnection` needs `psycopg`, and `reproit.instrument_redis()` needs `redis`.

```python
import os

import reproit

reproit.install()  # before imports that bind time, uuid4, or random functions
reproit.instrument_redis()

database = reproit.PgConnection.connect(os.environ["DATABASE_URL"], autocommit=True)


def app(event, context):
    row = database.execute("SELECT total_cents FROM orders WHERE id = %s", (1,)).fetchone()
    return {"statusCode": 200, "body": str(row[0])}


handler = reproit.wrap_lambda(app)  # with_lambda is the same
```

An ASGI app works through Mangum: `reproit.wrap_lambda(Mangum(asgi_app))`.

### Secrets

```bash
vercel env add REPROIT_KEY production       # the 64 hex digits in .reproit/local.key
vercel env add REPROIT_API_KEY production   # an ingest key
```

| Variable | Value |
|---|---|
| `REPROIT_KEY` | The 64 hex digits in `.reproit/local.key` |
| `REPROIT_API_KEY` | A Cloud API key. Use an `ingest` key in production |
| `REPROIT_CLOUD_URL` | Optional. Default `https://cloud.reproit.com` |

On Lambda, set these as secret environment variables of the function. The handler runs unrecorded if `REPROIT_KEY` or `REPROIT_API_KEY` is missing or invalid, or if Python has no PyNaCl. A missing or malformed `REPROIT_KEY` prints one warning.

| API key scope | Permits |
|---|---|
| `ingest` | Uploads |
| `ci` | Reads and check reports |
| `admin` | Everything |

### What is captured

| Lambda event | Recorded as |
|---|---|
| API Gateway REST and HTTP APIs, Function URLs, load balancers | A request |
| Every other event (SQS, EventBridge, a direct call) | A job with the event as its payload |

A capture is made for an exception, a status of 500 or more, a non-empty `batchItemFailures`, or a failed assertion or forced capture. The result or the error of the handler does not change.

| Runtime | Recorded calls and values |
|---|---|
| Node.js | `fetch`, `node:http` and `node:https` clients (axios, the AWS SDK), `pg`, `ioredis`, `redis`, the clock, random values, UUIDs, `recordValue`, `verifyAuth` |
| Python | `http.client` clients (urllib, requests, urllib3, boto3), `httpx`, psycopg and asyncpg through the `reproit` connection classes, redis-py after `instrument_redis()`, the clock, random values, UUIDs |

### Upload

- The upload happens before the function returns. On Vercel it goes to `waitUntil` when the platform gives one.
- Redaction and upload together take at most `timeoutSecs` (`timeout_secs`, default 5) and never run in the last 500 ms of the invocation.
- A slow or unavailable Cloud drops the capture.
- A failed or refused upload prints one line with the step and the HTTP status, at most once a minute.
- Redirects are not followed. HTTP 409 means that Cloud has the capture.

| Node.js option | Python option | Meaning |
|---|---|---|
| `service` | `service` | Service name |
| `cloudUrl` | `cloud_url` | Cloud base URL |
| `timeoutSecs` | `timeout_secs` | Time limit for redaction and upload. Default 5 |
| `cooldownSecs` | `cooldown_secs` | One capture per failure shape per window. Default 60 |
| `ignorePaths` | `ignore_paths` | Paths that are never captured |
| `internalHosts` | `internal_hosts` | Hosts that get the trace headers |
| `headers`, `fields` | `headers`, `fields` | Extra redaction |
| `jobName` | `job_name` | Job name of a Lambda event that is not HTTP |

### Redaction

- Redaction uses the same rules as the CLI. It covers the event, the message bodies in a batch, and HTTP replies.
- In outbound calls, only blocked headers and secrets already found elsewhere in the capture are replaced. A password that the app sends from its own config stays exact in the sealed capture.
- gRPC and protobuf bodies (by content type) are not searched or rewritten. They are stored exactly, inside the encrypted capture. Their headers are still redacted.
- As with the proxy, the reply bytes of Postgres and Redis are encrypted but not searched for secrets.

### Replay

```toml
# .reproit/config.toml: set one command
[app]
command = ["npx", "reproit-serverless-run", "lambda", "src/app.handler"]
# command = ["npx", "reproit-serverless-run", "vercel", "api/orders.mjs"]
# command = ["python", "-m", "reproit.lambda_run", "app.handler"]
```

`reproit <id>` then runs the function on your machine, offline. `keep` and `check` do not change.

### Serverless limits

All runtimes:

- Calls at module load, outside a handler, are not recorded. The setup of a database or Redis connection is the exception.
- A capture is dropped when a call cannot be recorded exactly: Postgres `COPY`, Redis pub/sub and `MONITOR`, a binary Redis value that the client decoded as text, a body over 4 MiB, or a size over the other capture limits.
- The cooldown starts before the upload. If that upload fails, the same failure on that instance is not captured again until the cooldown ends.
- A crash, a timeout, or an out-of-memory stop of the function ends the process, so there is no capture.
- In-process capture for Lambda is for Node.js and Python. Rust and .NET on Lambda are not supported.

Node.js:

- `postgres.js`, `pg-native`, MySQL, MongoDB, and gRPC have no recorder, so replay diverges. Use the proxy for these where you can.
- Put the node-redis password in `REDIS_URL`. With RESP3, node-redis sends its password in `HELLO`, and replay replaces that URL. A password from another variable makes the replay fail to connect.
- Lambda response streaming (`streamifyResponse`) and callback-style Lambda handlers are not supported.
- One Vercel instance can run several requests at the same time. Each `pg` query, also a named prepared statement, goes to the capture of the request that sent it. Lambda runs one invocation at a time.

Python:

- Other clients are not recorded, so their replay diverges. This includes `aiohttp` and a plain `psycopg.connect`.
- A capture is dropped for an HTTP response that the app did not read to its end, or a call that got no reply (also when a retry passed).
- A capture is dropped for psycopg pipeline mode, `executemany`, `copy`, `stream`, and server cursors.
- A capture is dropped for asyncpg `COPY`, or asyncpg on uvloop, which also prints a warning. Use the default asyncio loop.
- A capture is dropped for Redis push messages, or a text reader passed to `HTTPConnection.send`.
- `async def` handlers and a bare ASGI app are not supported. Use Mangum.
- Replay of `boto3` needs the same `AWS_REGION` as production.

Timing:

- Keep the function timeout above the run time of the handler plus the upload limit. The default Lambda timeout is 3 seconds, which can be too short.
- A cold start on a small Lambda function needs more than 2 seconds for its upload. A 128 MB `nodejs24.x` function lost its cold failure with a limit of 2 seconds and kept it with 5.

Tested:

- Deployed functions with one HTTPS call, cold and warm: AWS Lambda `nodejs24.x` (x86_64) and `python3.12` (arm64) behind a Function URL, and a Vercel Node.js 24 `(req, res)` function.
- Postgres, Redis, queue events, and the Vercel Web signature are tested locally only.

## Cloudflare Workers and Vercel Edge

```ts
import { withEdgeReproit, recordValue, verifyAuth, assert } from '@reproit/node/edge';
// Placeholders: replace these two with the helpers of your app.
import { loadFlags, verifyJwt } from './app-helpers.js';

export default {
  fetch: withEdgeReproit(async (request, env, ctx) => {
    const token = request.headers.get('authorization') ?? '';
    const flags = recordValue('flags', () => loadFlags());      // optional hooks
    const user = await verifyAuth(token, (t) => verifyJwt(t));  // await: replay answers at once
    const rows = await env.DB.prepare('SELECT * FROM orders WHERE user_id = ?').bind(user.id).all();
    assert(rows.results.length > 0, 'order not found');
    return Response.json(rows.results);
  }, { service: 'shop' }),
};
```

`loadFlags()` and `verifyJwt()` are not part of the SDK. `loadFlags()` returns your feature flags. `verifyJwt(token)` returns the claims, here with an `id`. If your app does not need them, remove the two hooks.

The example reads a D1 database through `env.DB`. Create the database and its table before you deploy:

```bash
npx wrangler d1 create shop   # prints the database_id for wrangler.toml
# After you add the [[d1_databases]] block below:
npx wrangler d1 execute shop --remote \
  --command "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id TEXT NOT NULL, total_cents INTEGER NOT NULL)"
```

For `wrangler dev`, run the `execute` command again with `--local` in place of `--remote`.

```bash
npx wrangler secret put REPROIT_KEY       # the 64 hex digits in .reproit/local.key
npx wrangler secret put REPROIT_API_KEY   # an ingest key
```

```toml
# wrangler.toml
compatibility_flags = ["nodejs_compat"]

[vars]
REPROIT_CLOUD_URL = "https://cloud.reproit.com" # optional, this is the default

[[d1_databases]]
binding = "DB" # the code reads env.DB
database_name = "shop"
database_id = "<the database_id that wrangler d1 create printed>"
```

A Worker cannot run the `reproit proxy` sidecar, so the adapter records in process. Without a valid `REPROIT_KEY` and an API key, it does not capture. `nodejs_compat` keeps concurrent requests apart.

Use an `ingest` [API key](#secrets) in production.

| What | Behavior |
|---|---|
| Capture | Status 500 or more, an unhandled exception (rethrown unchanged), or a failed `assert`, `unreachable`, or `captureNow` |
| Upload | Redacted with the same rules as the CLI, sealed with `REPROIT_KEY`, and sent through `ctx.waitUntil`. Every error fails open |
| Format | The same sealed RPIT1 capture and the same three upload calls as the CLI. Replay, `keep`, and `check` do not change |
| Recorded | The request, `Date.now`, `new Date()`, `Math.random`, `crypto.randomUUID`, `recordValue`, `verifyAuth`, and each `fetch` call with its reply |
| D1 | Bindings that look like D1 (or `d1: ["DB"]`) record each query and result. Replay answers them offline |
| Options | `service`, `cloudUrl`, `d1`, `cooldownSecs` (default 60), `ignorePaths`, `internalHosts`, `headers`, `fields` |
| Dependencies | Web standard APIs only (Web Crypto, `fetch`) and a vetted pure-JS XChaCha20-Poly1305 (`@noble/ciphers`) |

### Vercel Edge

```ts
import { withEdgeReproit } from '@reproit/node/edge';

const handler = withEdgeReproit(async (request) => Response.json(await price(request)));
export default (request, ctx) => handler(request, process.env, ctx);
```

Vercel passes no `env`, so give the wrapper `process.env`. The `ctx` of the function must have `waitUntil`.

### Edge replay

```toml
# .reproit/config.toml
[app]
command = ["node", "node_modules/@reproit/node/dist/edge-run.js", "worker.mjs", "--d1", "DB"]
```

Replay runs the Worker on Node, offline, with the recorded values and replies. Use `reproit <id>`, `reproit keep`, and `reproit check` as usual.

- `--d1 NAME` binds a stub that answers only from the capture. Another query, such as one that the fix changed, is a divergence (exit 3), also when the app catches the error. The output shows it as a `POST` to `http://d1.reproit.invalid/NAME/<method>`. To supply its result, pass the shown key to `--answer`. The `body` is what the D1 method returns.
- Run replay from the project root, because the Worker imports `@reproit/node/edge` from there.
- The runner passes `process.env` as `env`. Give `reproit` the same plain vars that the Worker had (such as an API base URL).

### Edge limits

- The adapter patches `Date`, `Math.random`, `crypto.randomUUID`, and `fetch` while any wrapped request runs. It restores them when the last one ends.
- With `AsyncLocalStorage` (`nodejs_compat` or `nodejs_als` on Workers, the default on Vercel Edge), each request keeps its own ticks and calls.
- Without it, one isolate has a single shared slot. Requests that overlap in time are marked ambiguous and not captured. A request that runs alone is captured normally.
- Tested with `wrangler dev`: two overlapping failures give 2 captures with `nodejs_compat` and 0 without. The adapter has no test on Vercel Edge.
- Code that runs after the handler returns (a streamed body, a `waitUntil` task) is outside the request and is not recorded.
- A capture is dropped as unreplayable for a request body over 4 MiB, a multipart or stream body on an outbound call, a failed outbound `fetch`, or an overlapping request without isolation.

### Rust Workers

```bash
cargo add reproit --features edge   # target wasm32-unknown-unknown
worker-build --release              # the [build] command of wrangler.toml
```

```rust
let recorder = reproit::edge::EdgeRecorder::new(&key, cloud_url, &api_key, "api")?;
let now = Date::now().as_millis() as f64;
let mut op = recorder.start(req.method().as_ref(), &target, &headers, &body, now);
// Handle the request. Call op.record_http(..) after each fetch.
if let Some(sealed) = op.finish(status, None) {
    let (recorder, transport) = (recorder.clone(), WorkerTransport);
    ctx.wait_until(async move {
        if let Err(e) = recorder.upload(sealed, &transport).await {
            console_error!("{e}");
        }
    });
}
```

`EdgeRecorder` records the same capture as the JavaScript adapter. You implement `reproit::edge::Transport` (here `WorkerTransport`) over `worker::Fetch`.

- Set `RequestRedirect::Manual` in the transport, because a followed redirect can send the API key to another host.
- Time comes from the caller, because `std::time` panics on Workers.
- A Rust Worker has no replay runner. Put the handler in a crate that the Worker and a native binary (axum with `ReproitLayer`) both use. Set `[app] command` to the native binary.
