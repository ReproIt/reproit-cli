# SDKs

The shims are thin, pure-language, and MIT licensed. They talk to the local `reproit` proxy. No native code goes into your app, and no driver is patched unless you turn on an auto-tagger.

| Language | Package | Inbound | Outbound header | Deterministic values |
|---|---|---|---|---|
| Node.js 24+ | `@reproit/node` | Express, Fastify, `withReproit` (Next.js, Hono) | `fetch`, `http`, `https` | `Date`, `Math.random`, `crypto.randomUUID`, `env()` |
| Python 3.12+ | `reproit` | ASGI (FastAPI, Starlette) | `httpx`, `urllib`, `http.client` | `time`, `datetime`, `random`, `uuid4`, `env()` |
| Rust | `reproit` | Tower layer (Axum) | `OutboundLayer`, `op_header()` | `time::now`, `rand::f64`, `uuid::new_v4`, `env` |
| .NET 8 | `Reproit` | ASP.NET Core middleware | `ReproitHandler` | `ReproitTimeProvider`, `NextDouble`, `NewGuid`, `Env` |

Wiring for each language is in [examples/](../examples). Rust and .NET details:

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
```

HTTPS through the proxy needs the dev CA. Rust `reqwest` and .NET on macOS ignore `SSL_CERT_FILE`: see [security.md](security.md#tls-notes).

## Attribution

When requests overlap, each database and cache call must carry its request's op ID.

- An untagged call goes to the only in-flight request.
- With several requests in flight, all become ambiguous: no capture, counted in `dropped_ambiguous`. `reproit proxy` and `reproit list` warn and name the protocol.
- Manual tagger: `tagSql` / `tag_sql` / `TagSql` prefixes `/*reproit:<op>*/`. MySQL uses the same comment. MongoDB uses the command `comment` (`"reproit:<op>"` or `tagSql("")`).

Or turn on an auto-tagger once at startup, before the first query:

| Language | Postgres | Redis |
|---|---|---|
| Node.js | `instrumentPg(pg)`: pools, clients, `pg.Query`, `pg-cursor`, `pg-query-stream`, Drizzle, `@prisma/adapter-pg` | `instrumentRedis(Redis)` (ioredis), `instrumentRedis(redis)` (node-redis, incl. `createClientPool`) |
| Python | `PgConnection`, `PgAsyncConnection` (psycopg 3), `AsyncpgConnection` (`connection_class=`) | `reproit.instrument_redis()` (redis-py, sync and asyncio) |
| .NET | `ReproitCommandInterceptor` (EF Core) | manual only |
| Rust | `tag_sql` | manual only |

Redis taggers send `REPROIT.OP <op>` before each command. The proxy answers it and never forwards it. Not tagged: pipelines, `MULTI`, pub/sub, ioredis commands sent before `ready`.

## Hooks

| Hook | Node.js | Python | Rust | .NET |
|---|---|---|---|---|
| Auth | `verifyAuth(t, fn)` | `verify_auth(t, fn)` | `verify_auth(t, fn)` | `Reproit.VerifyAuth(t, fn)` |
| Value | `recordValue(name, fn)` | `record_value(name, fn)` | `record_value(name, fn)` | `Reproit.RecordValue(name, fn)` |
| Job | `runOp(name, payload, fn)` | `run_op`, `run_op_async` | `run_op(...).await` | `Reproit.RunOp` |
| Forced capture | `captureNow(reason)` | `capture_now` | `capture_now` | `Reproit.CaptureNow` |
| Assertions | `assert`, `unreachable` | `assert_invariant`, `unreachable` | `assert`, `unreachable` | `Reproit.Assert`, `Reproit.Unreachable` |

- **Auth:** redaction turns tokens into `tok_<16 hex>` placeholders, which fail real verification. `verifyAuth` records only the returned claims (`null` on failure) and replays them without the signing key. Without it, a 401/403 on replay makes `reproit` refuse a verdict (exit 2). Rust returns `Result<T, AuthError<E>>`, claims must be `Serialize + DeserializeOwned`.
- **Value:** records in-memory reads (caches, feature flags) in order. Replay returns them in order, then falls back to live. Override with `--value` ([verification.md](verification.md#feature-flags---value)).
- **Job:** wraps a queue consumer or cron job. Replay runs `[app] command` and feeds the recorded payload to the first matching `runOp`.
- **Forced capture:** captures a silent failure, even on a `2xx`. Replay gives `still_fails` while the op still calls it.
- **Assertions:** call `captureNow` when false (`unreachable` always). They never throw.
