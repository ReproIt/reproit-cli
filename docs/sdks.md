# SDKs, Attribution, Auth, and Hooks

Repro It uses thin, pure-language shims (MIT licensed) paired with the local `reproit` wire proxy. No native code goes into your app, and database drivers are not patched unless you turn on an opt-in SQL or Redis auto-tagger.

| Language | Package | Inbound | Outbound header | Deterministic values | Starter |
|---|---|---|---|---|---|
| Node.js 24+ | `@reproit/node` (`sdk/node`) | Express, Fastify, `withReproit` (Next.js App Router, Hono) | `fetch`, `http`, `https` | `Date`, `Math.random`, `crypto.randomUUID`, `env()` | [examples/node](../examples/node) |
| Python 3.12+ | `reproit` (`sdk/python`) | ASGI (FastAPI, Starlette) | `httpx`, `urllib`, `http.client` | `time`, `datetime`, `random`, `uuid4`, `env()` | [examples/python](../examples/python) |
| Rust | `reproit` (`sdk/rust`) | Tower layer (Axum) | `OutboundLayer`, `op_header()` | `time::now`, `rand::f64`, `uuid::new_v4`, `env` | [examples/rust](../examples/rust) |
| .NET 8 | `Reproit` (`sdk/dotnet`) | ASP.NET Core middleware | `ReproitHandler` | `ReproitTimeProvider`, `NextDouble`, `NewGuid`, `Env` | [examples/dotnet](../examples/dotnet) |

Each shim also provides a manual SQL tagger (`tagSql`, `tag_sql`, `TagSql`) that prefixes `/*reproit:<op>*/` so pooled connections are attributed exactly.

## Setup in Rust

`ReproitLayer::from_env()` reads `REPROIT_CONTROL` and `REPROIT_MODE` and does nothing when they are unset. `ReproitLayer::new(addr, mode)` accepts an explicit address and `reproit::Mode` (`Record` or `Replay`). `OutboundLayer` is a unit struct (`.layer(OutboundLayer)`).

```rust
use reproit::{Mode, OutboundLayer, ReproitLayer};

let app = axum::Router::new().route("/orders", handler).layer(ReproitLayer::from_env());
// or: .layer(ReproitLayer::new("127.0.0.1:7410", Mode::Record))
let client = tower::ServiceBuilder::new().layer(OutboundLayer).service(http_client);

// Without a layer, add the header manually (None outside an op):
if let Some((name, op_id)) = reproit::op_header() { /* name is "x-reproit-op" */ }

// Claims must implement serde::Serialize + serde::de::DeserializeOwned:
let claims: Claims = reproit::verify_auth(token, |t| decode::<Claims>(t))?;
let now: std::time::SystemTime = reproit::time::now();
```

Use `reproit::rand::f64()`, `reproit::uuid::new_v4()`, and `reproit::env(name)` for the other deterministic values.

`reproit proxy` passes the dev CA via `SSL_CERT_FILE` (see [security.md](security.md)). `reqwest` with its default TLS backend ignores `SSL_CERT_FILE` on some platforms, causing HTTPS calls through the proxy to return 502; use a backend that reads system roots or pass `.reproit/ca.pem` via `reqwest::ClientBuilder::add_root_certificate`.

## Setup in .NET 8

The namespace is `ReproitSdk`, and the static class is `Reproit`:

```csharp
using ReproitSdk;
using ReproitSdk.EfCore;                     // EF Core only: Reproit.EfCore package

builder.Services.AddReproit();               // IHttpClientFactory headers and clock
var app = builder.Build();
app.UseReproit();                            // call first, before other middleware

Reproit.Assert(balance >= 0, "negative balance");
var total = await Reproit.RunOp("nightly-close", payload, async p => await CloseAsync(p));

// EF Core has no UseReproit(); add the command interceptor to DbContext options:
options.UseNpgsql(connectionString).AddInterceptors(new ReproitCommandInterceptor());
```

On macOS, .NET ignores `SSL_CERT_FILE`, so outbound HTTPS calls through `reproit proxy` fail with `PartialChain` unless `.reproit/ca.pem` is trusted in the macOS Keychain with `security add-trusted-cert` (see [security.md](security.md)). On Linux, .NET reads `SSL_CERT_FILE` automatically.

## Attribution

When two or more requests overlap, each database and cache call must carry its request's op ID. An untagged call goes to the only in-flight request; if multiple requests are in flight, all of them become ambiguous, write no capture, and increment `dropped_ambiguous` (`reproit proxy` and `reproit list` print a warning naming the untagged protocols).

Enable the opt-in auto-tagger once at startup (before the first query or command) so you need no manual `tagSql` calls:

| Language | Postgres | Redis |
|---|---|---|
| Node.js | `instrumentPg(pg)` | `instrumentRedis(Redis)` (`ioredis`), `instrumentRedis(redis)` (`node-redis`) |
| Python | `PgConnection`, `PgAsyncConnection` (`psycopg` 3), `AsyncpgConnection` (`connection_class=`) | `reproit.instrument_redis()` (`redis-py`, sync and asyncio) |
| .NET 8 | `ReproitCommandInterceptor` (`Reproit.EfCore`) | Manual / none |
| Rust | `tag_sql` | Manual / none |

```js
import pg from 'pg';
import Redis from 'ioredis';
import * as redis from 'redis';
import { instrumentPg, instrumentRedis } from '@reproit/node';

instrumentPg(pg);
instrumentRedis(Redis); // ioredis
instrumentRedis(redis); // node-redis: clients and createClientPool
```

- `instrumentPg` covers `pg` pools, clients, config objects, `pg.Query`, `pg-cursor`, `pg-query-stream`, Drizzle, and Prisma's `@prisma/adapter-pg`.
- Redis taggers send `REPROIT.OP <op>` on the same connection right before each command. The proxy handles it locally and never forwards it upstream. Pipelines, `MULTI`, pub/sub, and pre-`ready` `ioredis` commands are not tagged.
- MySQL uses the same `/*reproit:<op>*/` SQL comment tag. MongoDB uses the command `comment` option (`"reproit:<op>"` or `tagSql("")`), which the proxy strips before forwarding.

## Auth and redaction

Key handling, rotation, and the local HTTPS CA are documented in [security.md](security.md).

Redaction is on by default. Secrets (auth headers, cookies, fields like `password`/`token`, bearer tokens, JWTs, AWS/Stripe keys, private keys) are replaced by a per-capture HMAC placeholder `tok_<16 hex>`. The same secret gets the same placeholder across the inbound request and all outbound calls, and call keys are recomputed so session/API-key lookups replay cleanly with no live token stored.

### `verifyAuth`: in-process JWT/token verification

A placeholder fails cryptographic verification. Wrap token verification in `verifyAuth`: record mode runs your verifier and records only the returned claims (never the token); replay returns those claims without calling the verifier or needing the signing key.

| Language | Hook |
|---|---|
| Node.js | `verifyAuth(token, (t) => jwt.verify(t, secret))` |
| Python | `reproit.verify_auth(token, lambda t: jwt.decode(t, secret, algorithms=["HS256"]))` |
| Rust | `reproit::verify_auth(token, \|t\| decode(t))` -> `Result<T, AuthError<E>>` |
| .NET | `Reproit.VerifyAuth(token, t => Validate(t))` |

A failed check records `null` and raises the shim's auth replay error on replay. Without `verifyAuth`, an app that answers 401/403 on a redacted request causes replay to refuse `fixed` and exit with an error; set `[redact] inbound = false` in `.reproit/config.toml` only if you need the raw inbound request kept (still encrypted, not redacted).

### `recordValue`: in-memory state & feature flags

Wrap reads of in-memory state (caches, feature-flag maps, runtime config) in `recordValue`. Record mode stores the returned JSON values in order; replay returns them in order (falling back to live execution if unrecorded), and `--value <name>=<json>` overrides them during replay.

| Language | Hook |
|---|---|
| Node.js | `recordValue(name, () => flags.get("beta"))` |
| Python | `reproit.record_value(name, lambda: flags.get("beta"))` |
| Rust | `reproit::record_value(name, \|\| flags.get("beta"))` |
| .NET | `Reproit.RecordValue(name, () => flags["beta"])` |

## Jobs, forced captures, and assertions

- **Background jobs (`runOp`):** Wrap queue consumers, cron jobs, or webhook workers in `runOp(name, payload, fn)`. Replay runs `[app] command` and feeds the recorded payload to the first matching `runOp`.
- **Forced captures (`captureNow`):** Capture a silent failure even on a `2xx` response. Replay returns `still_fails` while the replayed op calls `captureNow`, and `fixed` once it stops.
- **Production-safe assertions (`assert` / `unreachable`):** `assert(balance >= 0, "negative balance")` calls `captureNow` when false and `unreachable(reason)` always does. Neither throws, so production keeps serving.

| Language | Jobs | Forced capture | Assertions |
|---|---|---|---|
| Node.js | `await runOp(name, payload, async (p) => ...)` | `captureNow(reason)` | `assert(cond, reason)`, `unreachable(reason)` |
| Python | `run_op(...)`, `await run_op_async(...)` | `capture_now(reason)` | `assert_invariant(cond, reason)`, `unreachable(reason)` |
| Rust | `run_op(name, payload, \|p\| async { ... }).await` | `capture_now(reason)` | `assert(cond, reason)`, `unreachable(reason)` |
| .NET | `await Reproit.RunOp(name, payload, async p => ...)` | `Reproit.CaptureNow(reason)` | `Reproit.Assert(cond, reason)`, `Reproit.Unreachable(reason)` |
