# SDKs

The shims are thin, pure-language, and MIT licensed. They talk to the local `reproit` proxy. No native code goes into your app, and no driver is patched unless you turn on an auto-tagger.

| Language | Package | Inbound | Outbound header | Deterministic values |
|---|---|---|---|---|
| Node.js 24+ | `@reproit/node` | Express, Fastify, `withReproit` (Next.js, Hono) | `fetch`, `http`, `https` | `Date`, `Math.random`, `crypto.randomUUID`, `env()` |
| Python 3.12+ | `reproit` | ASGI (FastAPI, Starlette), WSGI (Django) | `httpx`, `urllib`, `http.client` | `time`, `datetime`, `random`, `uuid4`, `env()` |
| Rust | `reproit` | Tower layer (Axum) | `OutboundLayer`, `op_header()` | `time::now`, `rand::f64`, `uuid::new_v4`, `env` |
| .NET 8 | `Reproit` | ASP.NET Core middleware | `ReproitHandler` | `ReproitTimeProvider`, `NextDouble`, `NewGuid`, `Env` |

## Setup

Start the proxy with `DATABASE_URL` and `REDIS_URL` set to your real servers. The proxy swaps them for its own ports in the app's environment:

```sh
DATABASE_URL=postgres://... REDIS_URL=redis://... reproit proxy -- node server.js
```

Repeats of the same failure within 60 s are captured once (`[record] cooldown_secs`, set 0 for load tests). When the proxy exits, it prints its health counters as one JSON line on stderr: `captures`, `ops_started`, `suppressed_duplicates`, `dropped_ambiguous`, `dropped_unattributed`, `dropped_too_large`, `dropped_incomplete`, `sink_errors`, and others.

Express and pg:

```js
import { expressMiddleware, expressErrors, instrumentPg } from '@reproit/node';
instrumentPg(pg);                  // once, before the first query
app.use(expressMiddleware());      // first
// ... routes ...
app.use(expressErrors());          // last
```

FastAPI and SQLAlchemy async (asyncpg):

```python
import reproit
reproit.install()                  # before the app imports datetime, uuid, or an HTTP client
app.add_middleware(reproit.ReproItMiddleware)
engine = create_async_engine(url, connect_args={"connection_class": reproit.AsyncpgConnection})
```

`PgConnection` and `PgAsyncConnection` (psycopg 3) need the `psycopg` package. Without it, `reproit.PgConnection` raises `AttributeError` that names it.

Axum:

```rust
let app = axum::Router::new()
    .route("/orders/{id}", axum::routing::get(order))
    .layer(reproit::ReproitLayer::from_env());
// in a handler: let sql = reproit::tag_sql("SELECT ...");
```

ASP.NET Core:

```csharp
builder.Services.AddReproit();
var app = builder.Build();
app.UseReproit();                  // first, before other middleware
```

Full apps for each language are in [examples/](../examples). Rust and .NET details:

```rust
use reproit::{Mode, OutboundLayer, ReproitLayer};
let app = axum::Router::new().route("/orders", handler).layer(ReproitLayer::from_env()); // no-op if REPROIT_CONTROL unset
// or ReproitLayer::new("127.0.0.1:7410", Mode::Record)
let client = tower::ServiceBuilder::new().layer(OutboundLayer).service(http_client);
if let Some((name, op_id)) = reproit::op_header() { /* manual "x-reproit-op" header */ }
```

```csharp
using ReproitSdk;                  // static class Reproit
using ReproitSdk.EfCore;           // Reproit.EfCore package
builder.Services.AddReproit();     // IHttpClientFactory headers and clock
app.UseReproit();                  // first, before other middleware
options.UseNpgsql(cs).AddInterceptors(new ReproitCommandInterceptor()); // EF Core
// SQL Server: options.UseSqlServer(cs).AddInterceptors(new ReproitCommandInterceptor());
```

SQL Server (`Microsoft.Data.SqlClient`, EF Core `UseSqlServer`): set `[env] mssql` to the variable that holds the ADO.NET string or `sqlserver://` URL (default `MSSQL_URL`). The interceptor tags each command, so EF Core needs no other change. A parameterized `SqlCommand` goes out as an `sp_executesql` RPC and a plain one as a batch. Call `Reproit.TagSql` on the text of a raw `SqlCommand`. A working app with `SqlClient` and EF Core is in [examples/mssql-dotnet](../examples/mssql-dotnet). The limits are in [development.md](development.md#limits).

HTTPS through the proxy needs the dev CA. Rust `reqwest` and .NET on macOS ignore `SSL_CERT_FILE`: see [security.md](security.md#tls-notes).

Prisma (Node):

- Prisma 7 needs a driver adapter. Use `@prisma/adapter-pg` over a `pg` Pool, which reaches the proxy through `DATABASE_URL` as plain Postgres.
- Call `instrumentPg(pg)` once before the first query, then `new PrismaClient({ adapter: new PrismaPg(pool) })`.
- Model queries and `$queryRaw` are tagged, recorded, and replayed offline. No TLS or SQL comment setup is needed.
- Without `instrumentPg`, concurrent failing requests are dropped as ambiguous.
- Prisma 6 with its default Rust engine (no adapter) cannot be tagged, so it records one request at a time.
- Checked with Prisma 7.10.1: 40 parallel requests gave 13 captures, each with only its own queries.

Django (Python):

```python
DATABASES = {"default": {"ENGINE": "reproit.django_db.postgresql", "NAME": "shop"}}
```

- Call `reproit.install()` at the top of `settings.py`, and serve `reproit.ReproItWsgiMiddleware(get_wsgi_application())` under a threaded server such as gunicorn `-k gthread`.
- Set `ENGINE` to `reproit.django_db.postgresql` in `DATABASES`. That one line tags ORM queries, `BEGIN`, `COMMIT`, savepoints, and the `DECLARE`, `FETCH`, and `CLOSE` of named cursors. Outside an operation the SQL is unchanged.
- `QuerySet.iterator()` works under load.
- `CONN_MAX_AGE` 0 and 60 both work. `OPTIONS["pool"]` and psycopg2 do not work with this backend, because they bypass `PgConnection`. With psycopg2 the import fails with `ImproperlyConfigured`.
- Checked with Django 6.1.4, psycopg 3.3.10, and gunicorn: 240 requests at 40 in flight gave 26 captures, each with only its own queries.

## Attribution

When requests overlap, each database and cache call must carry its request's op ID.

- An untagged call goes to the only in-flight request.
- With several requests in flight, all become ambiguous: no capture, counted in `dropped_ambiguous`. `reproit proxy` and `reproit list` warn and name the protocol.
- Manual tagger: `tagSql` / `tag_sql` / `TagSql` prefixes `/*reproit:<op>*/`. MySQL and SQL Server use the same comment. SQL Server also takes the `/* reproit:op=<op> */` form. MongoDB uses the command `comment` (`"reproit:<op>"` or `tagSql("")`). NATS, AMQP, and Kafka publishes take the op ID from a message header `reproit-op` (or `x-reproit-op`), whose value is the op ID or `tagSql("")`. The proxy leaves the header in the message.

Or turn on an auto-tagger once at startup, before the first query:

| Language | Postgres | Redis |
|---|---|---|
| Node.js | `instrumentPg(pg)`: pools, clients, `pg.Query`, `pg-cursor`, `pg-query-stream`, Drizzle, `@prisma/adapter-pg` | `instrumentRedis(Redis)` (ioredis), `instrumentRedis(redis)` (node-redis 6.4 or later, incl. `createClientPool`) |
| Python | `PgConnection`, `PgAsyncConnection` (psycopg 3), `AsyncpgConnection` (`connection_class=`) | `reproit.instrument_redis()` (redis-py, sync and asyncio) |
| .NET | `ReproitCommandInterceptor` (EF Core) | manual only |
| Rust | `tag_sql` | manual only |

Redis taggers send `REPROIT.OP <op>` before each command. The proxy answers it and never forwards it. Not tagged: pipelines, `MULTI`, pub/sub, ioredis commands sent before `ready`. StackExchange.Redis (.NET) cannot be tagged: it mixes the commands of all requests on one connection, so a tag can meet the command of another request. Its calls are recorded when one request or job is in flight. When they overlap, the captures are dropped and counted in `dropped_ambiguous`.

## Background jobs

A queue worker or a cron script is recorded like a request: the job name, payload, metadata, result, and every database, cache, HTTP, and broker call it makes. Secrets in the payload and metadata are redacted, and both together are at most 4 MiB.

Register the handler, call the replay function, then start the consumer:

```js
import { withReproitJob, replayJobs } from '@reproit/node';
const charge = withReproitJob('charge', async (order, metadata) => { /* ... */ });
await replayJobs();                // before the consumer starts
new Worker('payments', (job) => charge(job.data, { id: job.id }),
  { connection: { url: process.env.QUEUE_URL } });   // BullMQ
```

```python
@app.task                          # Celery
@reproit.job("charge", metadata=lambda: {"id": current_task.request.id})
def charge(order_id): ...
reproit.replay_jobs()              # last line of the tasks module
```

```rust
let charge = reproit::job("charge", |order: Order, meta: reproit::JobMeta| async move { /* ... */ });
charge.replay().await;             // once per job, before the consumer loop
charge.run(order, [("id", message_id)]).await?;
```

```csharp
ReproitJob.Register<Order, Receipt>("charge", async (order, metadata) => { /* ... */ });
await ReproitJob.ReplayAsync();    // before app.Run() or the consumer loop
await ReproitJob.RunAsync("charge", order, new Dictionary<string, string> { ["id"] = messageId });
```

- **Replay:** `reproit <id>` starts `[app] command`. The replay function runs the recorded job once, with no queue, and exits. In all other cases it does nothing. Without it, `reproit` says that the job never ran (exit 2). A cron script that calls its job at once does not need it.
- **Queue connection:** give the queue its own variable, such as `QUEUE_URL` or `CELERY_BROKER_URL`, and point it at the real server. If the queue shares `REDIS_URL` with the app, the consumer's own polling makes concurrent jobs ambiguous. BullMQ with 5 jobs at once kept 10 of 10 failures with its own variable and 4 of 10 with a shared one.
- **Concurrent jobs** need the tags in [Attribution](#attribution), as requests do.
- **Results:** with `[record] sample_success_cooldown_secs`, one passing job per name is kept with its return value as JSON. `reproit check` then reports a changed value or a missing write.
- **Errors** reach the queue unchanged, so it retries as before. Each attempt is one job.
- **Celery:** replay does not go through Celery, so `current_task` and `self.request` are not set. Read `reproit.job_metadata()` in the task. A `bind=True` task passes `self`, which is not JSON, so it runs unrecorded: put `@reproit.job` on a function that the task calls.
- **RQ and Dramatiq:** the decorator goes under `@dramatiq.actor` or on the RQ function. `rq worker` imports a task only when a message arrives, so use a worker script that imports the tasks, calls `reproit.replay_jobs()`, and then `Worker(...).work()`. Checked with Celery 5.7 (solo and prefork), RQ, Dramatiq, and BullMQ 6.9.
- Do not run a job inside a request handler. Two operations are then in flight, so untagged calls make both ambiguous.
- `runOp(name, payload, fn)` runs a job with no registration and no metadata.

## Hooks

| Hook | Node.js | Python | Rust | .NET |
|---|---|---|---|---|
| Auth | `verifyAuth(t, fn)` | `verify_auth(t, fn)` | `verify_auth(t, fn)` | `Reproit.VerifyAuth(t, fn)` |
| Value | `recordValue(name, fn)` | `record_value(name, fn)` | `record_value(name, fn)` | `Reproit.RecordValue(name, fn)` |
| Job | `withReproitJob`, `runJob`, `replayJobs`, `runOp` | `job`, `wrap_job`, `replay_jobs`, `run_op`, `run_op_async` | `job`, `run_op` | `ReproitJob`, `Reproit.RunOp` |
| Forced capture | `captureNow(reason)` | `capture_now` | `capture_now` | `Reproit.CaptureNow` |
| Assertions | `assert`, `unreachable` | `assert_invariant`, `unreachable` | `assert`, `unreachable` | `Reproit.Assert`, `Reproit.Unreachable` |

- **Auth:** redaction turns tokens into `tok_<16 hex>` placeholders, which fail real verification. `verifyAuth` records only the returned claims (`null` on failure) and replays them without the signing key. Without it, a 401/403 on replay makes `reproit` refuse a verdict (exit 2). Rust returns `Result<T, AuthError<E>>`, claims must be `Serialize + DeserializeOwned`.
- **Value:** records in-memory reads (caches, feature flags) in order. Replay returns them in order, then falls back to live. Override with `--value` ([verification.md](verification.md#feature-flags---value)).
- **Job:** see [Background jobs](#background-jobs).
- **Forced capture:** captures a silent failure, even on a `2xx`. Call it before the response ends or the job returns, because the outcome is sent then. Replay gives `still_fails` while the op still calls it.
- **Assertions:** call `captureNow` when false (`unreachable` always). They never throw.

## AWS Lambda and Vercel Functions

**Runtimes:** Node.js 24 or later (`nodejs24.x` on Lambda, the Node.js 24 setting on Vercel) and Python 3.12 or later. The Node.js 20 and 22 runtimes of Lambda are not supported.

These functions have no place for the `reproit proxy` sidecar, so the SDK records in process. It writes the same sealed capture as the CLI and uploads it to Repro It Cloud. `reproit <id>`, `keep`, and `check` do not change.

```ts
import pg from 'pg';
import Redis from 'ioredis';
import { instrumentPg, instrumentRedis, withLambda } from '@reproit/node/serverless';

instrumentPg(pg);       // before the first connection
instrumentRedis(Redis); // or the `redis` module (node-redis 6.4 or later)

export const handler = withLambda(async (event, context) => {
  const order = await loadOrder(JSON.parse(event.body).id);
  return { statusCode: 200, body: JSON.stringify(order) };
}, { service: 'shop' });
```

On Vercel, wrap each exported handler. Both signatures work:

```ts
export const POST = withVercel(async (request) => Response.json(await price(request))); // Web, Next.js routes
export default withVercel(async (req, res) => { res.status(200).json(await price(req)); }); // (req, res)
```

In Python, install the extra with `uv add 'reproit[serverless]'`:

```python
import reproit

reproit.install()
reproit.instrument_redis()

handler = reproit.wrap_lambda(app)  # also wrap_lambda(Mangum(asgi_app))
```

| What | Behavior |
|---|---|
| Lambda events | API Gateway REST and HTTP APIs, Function URLs, and load balancers are requests. Every other event (SQS, EventBridge, a direct call) is a job with the event as its payload |
| Capture | An exception, status 500 or more, a non-empty `batchItemFailures`, or a failed `assert`, `unreachable`, or `captureNow`. The result or the error of the handler does not change |
| Recorded in Node.js | `fetch`, `node:http` and `node:https` clients (axios, the AWS SDK), `pg`, `ioredis`, `redis`, the clock, random values, UUIDs, `recordValue`, and `verifyAuth` |
| Recorded in Python | `http.client` clients (urllib, requests, boto3), `httpx`, psycopg and asyncpg through the `reproit` connection classes, redis-py, the clock, random values, and UUIDs |
| Upload | Before the function returns. Redaction and upload together take at most `timeoutSecs` (default 5) and never in the last 500 ms of the invocation. On Vercel it goes to `waitUntil` when the platform gives one. A slow or unavailable Cloud drops the capture. A failed or refused upload prints one line with the step and the HTTP status, at most once a minute. Redirects are not followed. HTTP 409 means that Cloud has the capture |
| Node.js options | `service`, `cloudUrl`, `timeoutSecs`, `cooldownSecs` (default 60), `ignorePaths`, `internalHosts`, `headers` and `fields` (extra redaction), `jobName` (Lambda) |

Redaction uses the same rules as the CLI. It covers the event, the message bodies in a batch, and HTTP replies. In outbound calls only blocked headers and secrets already found elsewhere in the capture are replaced, so a password that the app sends from its own config stays exact in the sealed capture. gRPC and protobuf bodies (by content type) are not searched or rewritten: they are stored exactly, inside the encrypted capture. Their headers are still redacted. As with the proxy, the reply bytes of Postgres and Redis are encrypted but not searched for secrets.

Replay runs the function on your machine, offline. Set one of these in `.reproit/config.toml`:

```toml
[app]
command = ["npx", "reproit-serverless-run", "lambda", "src/app.handler"]
# command = ["npx", "reproit-serverless-run", "vercel", "api/orders.mjs"]
# command = ["python", "-m", "reproit.lambda_run", "app.handler"]
```

### Serverless limits

- Calls at module load, outside a handler, are not recorded. The setup of a database or Redis connection is the exception.
- A call that has no recorder makes the replay diverge: `postgres.js`, `pg-native`, MySQL, MongoDB, and gRPC in Node.js. Use the proxy for these where you can.
- A capture is dropped when the proxy stops recording a connection that the request uses (a compressed Kafka batch or MongoDB `OP_COMPRESSED`, for example). The proxy prints a warning and counts `dropped_incomplete`.
- A capture is dropped when a call cannot be recorded exactly: Postgres `COPY`, Redis pub/sub and `MONITOR`, a binary Redis value that the client decoded as text, or a body over 4 MiB.
- `redis` (node-redis) with RESP3 sends its password in `HELLO`. Put the password in `REDIS_URL`, because replay replaces that URL. A password from another variable makes the replay fail to connect.
- In Python, a capture is also dropped for an HTTP response that the app did not read to its end, a call that got no reply (also when a retry passed), psycopg pipeline mode, `executemany`, `stream`, and server cursors, a text reader passed to `HTTPConnection.send`, and asyncpg on uvloop, which also prints a warning. `aiohttp` and a plain `psycopg.connect` are not recorded. `async def` handlers are not supported.
- Replay of `boto3` needs the same `AWS_REGION` as production.
- The cooldown starts before the upload. If that upload fails, the same failure on that instance is not captured again until the cooldown ends.
- Tested on deployed functions with one HTTPS call, cold and warm: AWS Lambda `nodejs24.x` (x86_64) and `python3.12` (arm64) behind a Function URL, and a Vercel Node.js 24 `(req, res)` function. Postgres, Redis, queue events, and the Vercel Web signature are tested locally only.
- A cold start on a small Lambda function needs more than 2 seconds for its upload. A 128 MB `nodejs24.x` function lost its cold failure with a limit of 2 seconds and kept it with 5, which is the default since 0.4.2. Keep the function timeout above the run time of the handler plus this limit. The default function timeout of Lambda is 3 seconds, which can be too short.
- Python SDK 0.4.1 has two defects, corrected in 0.4.2. `wrap_lambda` could not upload to `cloud.reproit.com` (HTTP 403, error 1010), and `ReproItMiddleware` recorded nothing on uvloop, which `uvicorn[standard]` uses.
- Lambda response streaming (`streamifyResponse`) and callback-style Lambda handlers are not supported.
- One Vercel instance can run several requests at the same time. Each `pg` query, also a prepared statement with a name, goes to the capture of the request that sent it. Lambda runs one invocation at a time.
- A crash, a timeout, or an out-of-memory stop of the function ends the process, so there is no capture.
- In-process capture is for Node.js and Python. Rust and .NET on Lambda are not supported.

## Cloudflare Workers and Vercel Edge

A Worker cannot run the `reproit proxy` sidecar, so the edge adapter records in process. It writes the same sealed RPIT1 capture and uploads it to Repro It Cloud with the same three calls as the CLI. Replay, `keep`, and `check` do not change. The adapter uses Web standard APIs only (Web Crypto, `fetch`) and a vetted pure-JS XChaCha20-Poly1305 (`@noble/ciphers`).

```ts
import { withEdgeReproit, recordValue, verifyAuth, assert } from '@reproit/node/edge';

export default {
  fetch: withEdgeReproit(async (request, env, ctx) => {
    const flags = recordValue('flags', () => loadFlags());      // optional hooks
    const user = await verifyAuth(token, (t) => verifyJwt(t));  // await: replay answers at once
    const rows = await env.DB.prepare('SELECT * FROM orders WHERE id = ?').bind(id).all(); // D1
    assert(rows.results.length > 0, 'order not found');
    return Response.json(rows.results);
  }, { service: 'shop' }),
};
```

Set three bindings: `wrangler secret put REPROIT_KEY` (the 64 hex digits in `.reproit/local.key`), `wrangler secret put REPROIT_API_KEY`, and the var `REPROIT_CLOUD_URL` (default `https://cloud.reproit.com`). Without a valid key the wrapper does nothing. Add `compatibility_flags = ["nodejs_compat"]` so that concurrent requests stay apart (see the limits below).

| What | Behavior |
|---|---|
| Capture | Status 500 or more, an unhandled exception (rethrown unchanged), or a failed `assert`, `unreachable`, or `captureNow`. Redacted with the same rules as the CLI, sealed with `REPROIT_KEY`, and uploaded through `ctx.waitUntil`. Every error fails open |
| Recorded | The request, `Date.now`, `new Date()`, `Math.random`, `crypto.randomUUID`, `recordValue`, `verifyAuth`, and each `fetch` call with its reply |
| D1 | Bindings that look like D1 (or `d1: ["DB"]`) record each query and result as a value in the capture. Replay answers them offline |
| Options | `service`, `cloudUrl`, `d1`, `cooldownSecs` (default 60), `ignorePaths`, `internalHosts`, `headers` and `fields` (extra redaction) |

Replay runs the Worker on Node, offline, with the recorded values and replies. Put this in `.reproit/config.toml`, then use `reproit <id>`, `reproit keep`, and `reproit check` as usual:

```toml
[app]
command = ["node", "node_modules/@reproit/node/dist/edge-run.js", "worker.mjs", "--d1", "DB"]
```

`--d1 NAME` binds a stub that answers only from the capture. Run replay from the project root, because the Worker imports `@reproit/node/edge` from there. The runner passes `process.env` as `env`, so give `reproit` the same plain vars the Worker had (such as an API base URL). A request body over 4 MiB, a multipart or stream body on an outbound call, a failed outbound `fetch`, or an overlapping request without isolation makes that capture unreplayable, so it is dropped.

Concurrency limits:

- The adapter patches `Date`, `Math.random`, `crypto.randomUUID`, and `fetch` while any wrapped request runs, and restores them when the last one ends.
- With `AsyncLocalStorage` (`nodejs_compat` or `nodejs_als` on Workers, the default on Vercel Edge) each request keeps its own ticks and calls.
- Without it, one isolate has a single shared slot. Requests that overlap in time are marked ambiguous and not captured. A request that runs alone is captured normally. Tested with `wrangler dev`: two overlapping failures give 2 captures with `nodejs_compat` and 0 without.
- Code that runs after the handler returns (a streamed body, a `waitUntil` task) is outside the request and is not recorded.
- Rust Workers: build with the `edge` feature (`cargo add reproit --features edge`, target `wasm32-unknown-unknown`). `reproit::edge::EdgeRecorder` records the same capture. You pass a `Transport` that wraps `worker::Fetch` with `RequestRedirect::Manual`, because a followed redirect can send the API key to another host. Then call `ctx.wait_until(recorder.upload(sealed, &transport))`. Time comes from the caller, because `std::time` panics on Workers. Build with `worker-build --release` (the `[build] command` of `wrangler.toml`). There is no replay runner for a Rust Worker: put the handler in a crate that the Worker and a native binary (axum with `ReproitLayer`) both use, and set `[app] command` to the native binary.
