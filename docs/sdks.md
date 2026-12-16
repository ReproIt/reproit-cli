# SDKs, Attribution, Auth, and Hooks

The shims are thin, pure-language, and MIT licensed. They talk to the local `reproit` wire proxy.
No native code goes into your app.
Database drivers are not patched unless you turn on an opt-in SQL or Redis auto-tagger.

| Language | Package | Inbound | Outbound header | Deterministic values | Starter |
|---|---|---|---|---|---|
| Node.js 24+ | `@reproit/node` (`sdk/node`) | Express, Fastify, `withReproit` (Next.js App Router, Hono) | `fetch`, `http`, `https` | `Date`, `Math.random`, `crypto.randomUUID`, `env()` | [examples/node](../examples/node) |
| Python 3.12+ | `reproit` (`sdk/python`) | ASGI (FastAPI, Starlette) | `httpx`, `urllib`, `http.client` | `time`, `datetime`, `random`, `uuid4`, `env()` | [examples/python](../examples/python) |
| Rust | `reproit` (`sdk/rust`) | Tower layer (Axum) | `OutboundLayer`, `op_header()` | `time::now`, `rand::f64`, `uuid::new_v4`, `env` | [examples/rust](../examples/rust) |
| .NET 8 | `Reproit` (`sdk/dotnet`) | ASP.NET Core middleware | `ReproitHandler` | `ReproitTimeProvider`, `NextDouble`, `NewGuid`, `Env` | [examples/dotnet](../examples/dotnet) |

Each shim has a manual SQL tagger (`tagSql`, `tag_sql`, `TagSql`).
It prefixes `/*reproit:<op>*/` so pooled connections are attributed exactly.

## Setup in Rust

- `ReproitLayer::from_env()` reads `REPROIT_CONTROL` and `REPROIT_MODE`. It does nothing when they are unset.
- `ReproitLayer::new(addr, mode)` takes an explicit address and a `reproit::Mode` (`Record` or `Replay`).
- `OutboundLayer` is a unit struct (`.layer(OutboundLayer)`).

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

Other deterministic values: `reproit::rand::f64()`, `reproit::uuid::new_v4()`, `reproit::env(name)`.

`reproit proxy` passes the dev CA through `SSL_CERT_FILE` ([security.md](security.md)).
On some platforms, `reqwest` with its default TLS backend ignores `SSL_CERT_FILE`, so HTTPS calls through the proxy return 502.
Fix: use a backend that reads system roots, or pass `.reproit/ca.pem` to `reqwest::ClientBuilder::add_root_certificate`.

## Setup in .NET 8

The namespace is `ReproitSdk`. The static class is `Reproit`.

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

On macOS, .NET ignores `SSL_CERT_FILE`. Outbound HTTPS through `reproit proxy` fails with `PartialChain` until you trust `.reproit/ca.pem` in the Keychain ([security.md](security.md#net-on-macos)).
On Linux, .NET reads `SSL_CERT_FILE`.

## Attribution

When requests overlap, each database and cache call must carry its request's op ID.

- An untagged call goes to the only in-flight request.
- With several requests in flight, all of them become ambiguous. They write no capture and increment `dropped_ambiguous`.
- `reproit proxy` and `reproit list` print a warning that names the untagged protocols.

Turn on the opt-in auto-tagger once at startup, before the first query or command. Then you need no manual `tagSql` calls.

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
- Redis taggers send `REPROIT.OP <op>` on the same connection right before each command. The proxy handles it locally and never forwards it.
- Not tagged: Redis pipelines, `MULTI`, pub/sub, and `ioredis` commands sent before `ready`.
- MySQL uses the same `/*reproit:<op>*/` SQL comment.
- MongoDB uses the command `comment` option (`"reproit:<op>"` or `tagSql("")`). The proxy strips it before forwarding.

## Auth and redaction

Key handling, rotation, and the local HTTPS CA are in [security.md](security.md).

Redaction is on by default.

- Secrets become a per-capture HMAC placeholder `tok_<16 hex>`: auth headers, cookies, fields like `password`/`token`, bearer tokens, JWTs, AWS/Stripe keys, private keys.
- One secret gets the same placeholder in the inbound request and in all outbound calls.
- Call keys are recomputed, so session and API-key lookups replay cleanly with no live token stored.

### `verifyAuth`: in-process JWT/token verification

A placeholder fails cryptographic verification, so wrap token verification in `verifyAuth`.

- Record mode runs your verifier and records only the returned claims, never the token.
- Replay returns those claims. It does not call the verifier or need the signing key.

| Language | Hook |
|---|---|
| Node.js | `verifyAuth(token, (t) => jwt.verify(t, secret))` |
| Python | `reproit.verify_auth(token, lambda t: jwt.decode(t, secret, algorithms=["HS256"]))` |
| Rust | `reproit::verify_auth(token, \|t\| decode(t))` -> `Result<T, AuthError<E>>` |
| .NET | `Reproit.VerifyAuth(token, t => Validate(t))` |

- A failed check records `null`. On replay, it raises the shim's auth replay error.
- Without `verifyAuth`, an app that answers 401/403 to a redacted request makes replay refuse `fixed` and exit with an error.
- To keep the raw inbound request (still encrypted, not redacted), set `[redact] inbound = false` in `.reproit/config.toml`. Do this only if you need it.

### `recordValue`: in-memory state and feature flags

Wrap reads of in-memory state (caches, feature-flag maps, runtime config) in `recordValue`.

- Record mode stores the returned JSON values in order.
- Replay returns them in order. An unrecorded read falls back to live execution.
- `--value <name>=<json>` overrides them during replay ([verification.md](verification.md#feature-flag-flips---value)).

| Language | Hook |
|---|---|
| Node.js | `recordValue(name, () => flags.get("beta"))` |
| Python | `reproit.record_value(name, lambda: flags.get("beta"))` |
| Rust | `reproit::record_value(name, \|\| flags.get("beta"))` |
| .NET | `Reproit.RecordValue(name, () => flags["beta"])` |

## Jobs, forced captures, and assertions

- **Background jobs (`runOp`):** wrap queue consumers, cron jobs, or webhook workers in `runOp(name, payload, fn)`. Replay runs `[app] command` and feeds the recorded payload to the first matching `runOp`.
- **Forced captures (`captureNow`):** capture a silent failure, even on a `2xx` response. Replay returns `still_fails` while the replayed op calls `captureNow`, and `fixed` once it stops.
- **Production-safe assertions (`assert` / `unreachable`):** `assert(balance >= 0, "negative balance")` calls `captureNow` when false. `unreachable(reason)` always does. Neither throws, so production keeps serving.

| Language | Jobs | Forced capture | Assertions |
|---|---|---|---|
| Node.js | `await runOp(name, payload, async (p) => ...)` | `captureNow(reason)` | `assert(cond, reason)`, `unreachable(reason)` |
| Python | `run_op(...)`, `await run_op_async(...)` | `capture_now(reason)` | `assert_invariant(cond, reason)`, `unreachable(reason)` |
| Rust | `run_op(name, payload, \|p\| async { ... }).await` | `capture_now(reason)` | `assert(cond, reason)`, `unreachable(reason)` |
| .NET | `await Reproit.RunOp(name, payload, async p => ...)` | `Reproit.CaptureNow(reason)` | `Reproit.Assert(cond, reason)`, `Reproit.Unreachable(reason)` |
