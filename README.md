# Repro It

Install (macOS on Apple silicon, Linux x86_64 and arm64). The script downloads the release
archive and verifies its SHA-256 checksum. It works only after the first release is published.
Until then, build the CLI from source (see [Build from source](#build-from-source)).

```sh
curl -fsSL https://github.com/ReproIt/reproit-cli/releases/latest/download/install.sh | sh
reproit init -- node server.js
```

Add the shim (MIT) to the app, one line per language:

```sh
npm install @reproit/node        # Node.js 24 or later
uv add reproit                   # Python 3.12 or later (or: pip install reproit)
cargo add reproit                # Rust (tower and axum)
dotnet add package Reproit       # .NET 8 (and Reproit.EfCore for EF Core)
```

The package registries are not set up yet. `.github/workflows/publish-sdks.yml` publishes the
four shims when its registry secrets are set. Until the first publish, install each shim from a
checkout of this repository, as shown next.

## Build from source

Build the CLI from a checkout of this repository:

```sh
cargo build --release -p reproit-cli
```

The binary is `target/release/reproit`. Copy it onto your `PATH`.

Install a shim from the same checkout. The paths below are relative to your app, and assume
the checkout sits next to it as `../reproit-cli`:

```sh
(cd ../reproit-cli/sdk/node && npm ci && npm run build)   # once: the package ships `dist`
npm install ../reproit-cli/sdk/node
uv add --editable ../reproit-cli/sdk/python
cargo add reproit --path ../reproit-cli/sdk/rust
dotnet add reference ../reproit-cli/sdk/dotnet/Reproit/Reproit.csproj
dotnet add reference ../reproit-cli/sdk/dotnet/Reproit.EfCore/Reproit.EfCore.csproj   # EF Core only
```

`dotnet` is not on the `PATH` after a default .NET install with the `dotnet-install` script. It
installs to `~/.dotnet`, so call `~/.dotnet/dotnet` or add that folder to `PATH`. The CI of this
repository uses `$HOME/.dotnet/dotnet`.

`reproit init` writes `.reproit/local.key`, the capture key. It also writes a development
HTTPS CA for the proxy: `.reproit/ca.pem` (certificate), `.reproit/ca.key` (its private key),
and `.reproit/ca-bundle.pem` (the CA plus your system roots). `reproit proxy` hands the bundle to
the app through `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, and `REQUESTS_CA_BUNDLE`. The CA is not
added to the system trust store. See [docs/security.md](docs/security.md).

Repro It replays a failed production request on your machine. You fix the bug, then you prove
the fix with the real request, offline, with no database, cache, or network.

Repro It is a wire proxy plus thin shims. One Rust binary, `reproit`, runs local proxies for
Postgres, Redis, MySQL, MongoDB, and outbound HTTP. A small shim in the app (Node.js, Python,
Rust, or .NET) marks each inbound request and makes the clock, random values, UUIDs, and
environment reads deterministic. No native code goes into the app. Database drivers are not
patched, unless you turn on an opt-in SQL auto-tagger, which wraps only the query call.

## How it works

```text
app + shim --NDJSON over loopback--> reproit control server
app --HTTP_PROXY / DATABASE_URL / REDIS_URL / MYSQL_URL / MONGODB_URL--> reproit proxies
    --> real services (record only)
```

- Record (`reproit proxy`): the proxies forward every call and record the call and the reply.
  The shim reports each request start and end. A request that ends with status 500 or more,
  or with an unhandled exception, becomes a capture. A request that is open when the app
  process ends (crash, SIGKILL, OOM kill) becomes a `process_crashed` capture with the calls
  recorded before the end. Captures are redacted, encrypted (XChaCha20-Poly1305), and written
  to a local folder, an S3-compatible bucket, or Repro It Cloud. Every proxy or shim fault fails open: the app
  runs as if Repro It were absent.
- Replay (`reproit <id>`): the proxies answer from the capture and open no upstream socket.
  A call that the capture does not hold stops replay with a `diverged` result. The result
  names the call and gives the exact `--answer` command. The answer file shapes are in
  [docs/answers.md](docs/answers.md).
- Trace replay (`reproit trace <trace_id>`): a request that failed across services replays
  with every service on your machine. See [Multi-service replay](#multi-service-replay).

The full contract is in [docs/protocol.md](docs/protocol.md).

## Use

```sh
reproit init -- node server.js      # writes .reproit/config.toml and the local key
reproit proxy -- node server.js     # record: runs the app behind the proxies
reproit list [--kept|--all] [--success] [--json]   # [bug] and [success] captures
reproit <id>                        # replay: still_fails, then fixed after your fix
reproit <id> --answer <call_key> answer.json   # give a reply for a new call
reproit <id> --value opt_enabled=false   # replay with a flag flipped (also check, trace)
reproit <id> --answer <call_key> fault.json   # {"error": "timeout"}: test a retry path
reproit keep <id>                   # keep the fixed replay as a check (commit .reproit/checks)
reproit keep <id> --name "<name>"   # the same, with a display name: lists show name (id)
reproit keep <id> --answer <call_key> answer.json   # keep it with the answer stored in the check
reproit keep --update <id> --answer <call_key> answer.json   # new answers for a kept check
reproit trace <trace_id>            # replay one request across all services of the system
reproit keep <trace_id>             # keep a fixed trace as a check
reproit check [--report] [--diff] [--markdown]   # in CI: PASS [bug] <id>, or REGRESSION [success] <id> ...
                                    # or REGRESSION trace <id>
reproit create <spec.json|-> [--name N] [--json]   # author a bug capture: sealed if it fails
reproit create <spec.json> --success   # author a success check: sealed if it passes (2xx)
reproit rename <id> "<name>"        # rename a kept check (Cloud too); "" clears; IDs stay the key
reproit remove <id>                 # delete from the sink (Cloud too) and from the checks
reproit remove <id> --kept-only     # delete only the kept check, the capture stays in the sink
reproit init --cloud [URL]          # send captures to Repro It Cloud
reproit mcp                         # MCP server for coding agents
```

`init` writes `.reproit/local.key` (ignored by git). `reproit` finds it in development. In
production and CI, set `REPROIT_KEY` instead.

If a capture cannot be written to the sink, `reproit proxy` prints one line to stderr at once,
for example `reproit: could not save capture <id> to Repro It Cloud: <reason>`. It prints at most
one such line every 10 seconds, with a count of the failures it held back. The exit stats count
every failed write as `sink_errors`.

### Step through in a debugger

`reproit <id> --debug` turns off the ready, request, and proxy idle time limits, so a paused
breakpoint does not end the replay. The app gets the terminal (stdin, stdout, and stderr), so
`pdb`, `gdb`, and `lldb` work in it. A command after `--` replaces `[app] command`, with the same
replay environment. `--answer` and `--value` work as usual.

```sh
reproit <id> --debug                # the [app] command, with no time limits
reproit <id> --debug -- node --inspect-brk=9229 server.js
reproit <id> --debug -- uv run python -m debugpy --listen 5678 --wait-for-client -m uvicorn app:app
reproit <id> --debug -- lldb -- ./target/debug/app
```

Add the shim to the app:

| Language | Package | Inbound | Outbound header | Deterministic values |
|---|---|---|---|---|
| Node.js | `sdk/node` (`@reproit/node`) | Express, Fastify, `withReproit` (Web `Request` to `Response`: Next.js App Router, Hono) | `fetch`, `http`, `https` | `Date`, `Math.random`, `crypto.randomUUID`, `env()` |
| Python | `sdk/python` (`reproit`) | ASGI (FastAPI, Starlette) | httpx, `urllib`, `http.client` | `time`, `datetime`, `random`, `uuid4`, `env()` |
| Rust | `sdk/rust` (`reproit`) | tower layer (axum) | `OutboundLayer`, `op_header()` | `time::now`, `rand::f64`, `uuid::new_v4`, `env` |
| .NET 8 | `sdk/dotnet` (`Reproit`) | ASP.NET Core middleware | `ReproitHandler` | `ReproitTimeProvider`, `NextDouble`, `NewGuid`, `Env` |

Each shim also has a SQL tagger (`tagSql`, `tag_sql`, `TagSql`) that adds
`/*reproit:<op>*/`, so that pooled connections are attributed exactly. The .NET package
`Reproit.EfCore` adds the tag to every EF Core command.

### Setup in Rust and .NET

Rust (axum). `ReproitLayer::from_env()` reads `REPROIT_CONTROL` and `REPROIT_MODE`, and does
nothing when they are unset. `ReproitLayer::new(addr, mode)` takes the control address and a
`reproit::Mode` (`Record` or `Replay`). `OutboundLayer` is a unit struct, so write
`.layer(OutboundLayer)`. It wraps a tower HTTP client service and adds the op headers.

```rust
use reproit::{Mode, OutboundLayer, ReproitLayer};

let app = axum::Router::new().route("/orders", handler).layer(ReproitLayer::from_env());
// or: .layer(ReproitLayer::new("127.0.0.1:7410", Mode::Record))
let client = tower::ServiceBuilder::new().layer(OutboundLayer).service(http_client);

// Without a layer, add the header by hand. It is None outside an op.
if let Some((name, op_id)) = reproit::op_header() { /* name is "x-reproit-op" */ }
// The claims type needs serde::Serialize and serde::de::DeserializeOwned.
let claims: Claims = reproit::verify_auth(token, |t| decode::<Claims>(t))?;
let now: std::time::SystemTime = reproit::time::now(); // a SystemTime, not a number
```

`reproit::time::now()` returns a `SystemTime`. Use `reproit::rand::f64()`, `reproit::uuid::new_v4()`,
and `reproit::env(name)` for the other deterministic values.

The proxy hands the app a CA through `SSL_CERT_FILE` (see [docs/security.md](docs/security.md)).
reqwest with its default TLS backend does not read `SSL_CERT_FILE`, so an HTTPS call through the
proxy fails (the upstream answers 502). Use a backend that reads the system roots, or pass the CA
yourself with `reqwest::ClientBuilder::add_root_certificate` from `.reproit/ca.pem`.

.NET 8. The namespace is `ReproitSdk`, and the static class is `Reproit`:

```csharp
using ReproitSdk;
using ReproitSdk.EfCore;                     // EF Core only: Reproit.EfCore package

builder.Services.AddReproit();               // IHttpClientFactory headers and the clock
var app = builder.Build();
app.UseReproit();                            // call it first, before other middleware

Reproit.Assert(balance >= 0, "negative balance");
var total = await Reproit.RunOp("nightly-close", payload, async p => await CloseAsync(p));

// EF Core has no UseReproit(). Add the command interceptor to the DbContext options:
options.UseNpgsql(connectionString).AddInterceptors(new ReproitCommandInterceptor());
```

On macOS, .NET ignores `SSL_CERT_FILE`, so an outbound HTTPS call through `reproit proxy` fails
with `PartialChain` unless the system trusts the proxy CA. Trust `.reproit/ca.pem` in the macOS
Keychain with `security add-trusted-cert` (see [docs/security.md](docs/security.md)). On Linux,
.NET reads `SSL_CERT_FILE`, which `reproit proxy` sets.

## Attribution

Each database and cache call must carry the op ID of its request when requests overlap. A call
without the op tag goes to the only request in flight. When two or more requests are in flight,
an untagged call makes all of them ambiguous. Ambiguous requests write no capture and are
counted as `dropped_ambiguous`. `reproit proxy` and `reproit list` then print a warning that
names each protocol with untagged concurrent traffic:

```text
WARNING: 10 failed requests were dropped: untagged concurrent redis traffic made them
ambiguous. Tag calls with the op ID (see "Attribution" in the README).
```

The fix is an opt-in auto-tagger for each driver. Set it up once at startup, before the first
query or command. Then you need no `tagSql` calls.

| Language | Postgres | Redis |
|---|---|---|
| Node.js | `instrumentPg(pg)` | `instrumentRedis(Redis)` (ioredis), `instrumentRedis(redis)` (node-redis module) |
| Python | `PgConnection`, `PgAsyncConnection` (psycopg 3, `.connect(url)`), `AsyncpgConnection` (`connection_class=`) | `reproit.instrument_redis()` (redis-py, sync and asyncio) |

```js
import pg from 'pg';
import Redis from 'ioredis';
import * as redis from 'redis';
import { instrumentPg, instrumentRedis } from '@reproit/node';

instrumentPg(pg);
instrumentRedis(Redis); // ioredis
instrumentRedis(redis); // node-redis: clients and createClientPool pools
```

`instrumentPg` covers `pg` pools and clients, class config objects, and submitted query objects
(`pg.Query`, `pg-cursor`, `pg-query-stream`). Drizzle and Prisma's `@prisma/adapter-pg` call
through them too (all are tested).

The Redis taggers send `REPROIT.OP <op>` on the same connection just before each command. The
Redis proxy answers it itself and never sends it to the server, so Redis and managed Redis
services never see it. The tagger drops the answer, so the app never sees it either. Pipelines,
`MULTI` transactions, and pub/sub are not tagged. ioredis commands sent before the client is
`ready` are not tagged. The Rust and .NET shims have no Redis tagger.

MySQL uses the same SQL tag. For MongoDB, put the tag in the command's `comment` option:
`"reproit:<op>"`, or the output of `tagSql("")`. The proxy removes it before the server sees it.

## Auth and redaction

Key handling, rotation, and the HTTPS CA are in [docs/security.md](docs/security.md).

Redaction is on by default. Each secret becomes a placeholder `tok_<16 hex>`, an HMAC of the
secret under a random key that exists only while one capture is redacted. Secrets are the
values of auth headers and cookies, JSON fields such as `password` and `token`, and bearer
tokens, JWTs, AWS keys, and private keys in text. A secret from the inbound request or an HTTP
reply gets the same placeholder in every place of the capture, also in the Postgres, MySQL,
Redis, and HTTP calls that hold it. Call keys are computed again, so a session or API-key lookup
replays: the app gets the placeholder and sends it to the same lookup. No live token is stored.

A placeholder fails real verification. Wrap an in-process JWT or token check in the shim's
verify-auth hook. In record mode it runs the real check and records only the claims that it
returns. In replay it returns those claims and never calls the check, so the signing secret is
not needed and an expired token still replays.

| Language | Hook |
|---|---|
| Node.js | `verifyAuth(token, (t) => jwt.verify(t, secret))` |
| Python | `reproit.verify_auth(token, lambda t: jwt.decode(t, secret, algorithms=["HS256"]))` |
| Rust | `reproit::verify_auth(token, \|t\| decode(t))` gives `Result<T, AuthError<E>>` |
| .NET | `Reproit.VerifyAuth(token, t => Validate(t))` |

An app that reads in-memory state (a cache, a feature-flag map) can pass each read through a record
hook. In record mode the read runs and its result is kept, and replay returns the kept results in
order, so a fresh process sees the same values. A read that is not recorded runs live.

`--value <name>=<json>` (repeatable, on `reproit <id>`, `trace`, and `check`) gives every
read of `name` that JSON value in replay, also when the capture never read `name`. Run
`reproit check --value opt_enabled=false` to replay the kept success checks with a flag
flipped before you flip it in production: a changed response, a missing write, or a crash
is a `regression`, all offline with `upstream_sockets` 0. A `--value` check is never reported
to Repro It Cloud. A string needs JSON quotes:
`--value 'plan="pro"'`.

| Language | Hook |
|---|---|
| Node.js | `recordValue(name, () => flags.get("beta"))` |
| Python | `reproit.record_value(name, lambda: flags.get("beta"))` |
| Rust | `reproit::record_value(name, || flags.get("beta"))` |
| .NET | `Reproit.RecordValue(name, () => flags["beta"])` |

A failed check in record mode is recorded as `null`, and replay then throws the shim's auth
replay error. An app without the hook may answer 401 or 403 to the replayed request. Replay
then refuses to say `fixed` and exits with an error. `[redact] inbound = false` in
`.reproit/config.toml` keeps the inbound request exact (encrypted, not redacted).

## Jobs and forced captures

A failure outside an inbound HTTP request, such as a queue worker, a cron run, or a webhook
consumer, is an op too. Wrap the work in `runOp(name, payload, fn)`. It uses the same control
socket and proxies, and the capture holds the payload. Replay starts `[app] command` and gives
the recorded payload to the first `runOp` with that name, so the app must reach that call (for
example a cron script, or a worker with a one-shot flag).

`captureNow(reason)` inside an op writes a capture even when the op ends with a 2xx status. Use
it for silent errors, for example a charge that does not match the order total. Replay gives
`still_fails` while the replayed op calls `captureNow` again, and `fixed` when it does not.

| Language | Jobs | Forced capture |
|---|---|---|
| Node.js | `await runOp(name, payload, async (p) => ...)` | `captureNow(reason)` |
| Python | `run_op(name, payload, fn)`, `await run_op_async(name, payload, fn)` | `capture_now(reason)` |
| Rust | `run_op(name, payload, \|p\| async move { ... }).await` (an `Err` fails the op) | `capture_now(reason)` |
| .NET | `await Reproit.RunOp(name, payload, async p => ...)` | `Reproit.CaptureNow(reason)` |

### Production-safe assertions

`reproit.assert(balance >= 0, "negative balance")` calls `captureNow("negative balance")` when
the condition is false, and `unreachable(reason)` always does. Neither throws, so production keeps
serving. Python names it `assert_invariant`. .NET has `Reproit.Assert` and `Reproit.Unreachable`.

## Multi-service replay

A request that goes through several services gets one trace ID. The edge service makes it, and
the shims send it on in `x-reproit-trace`, with the calling op in `x-reproit-parent`, to the
hosts in `[trace] internal_hosts`. Every service records its own redacted, encrypted capture in
its own sink with its own key. There is no central coordinator.

```toml
# .reproit/config.toml of the gateway
[trace]
service = "gateway"                     # default: the project folder name
internal_hosts = ["billing:8102"]       # host or host:port of services that record too
```

List the services of the system in `.reproit/system.toml`, or give them with
`--service name=path[:command]` (paths relative to the current folder):

```toml
[[service]]
name = "gateway"
path = "."
[[service]]
name = "billing"
path = "../billing"                     # its own repository, with its own .reproit/
```

`reproit trace <trace_id>` finds the captures with that trace ID in each service's sink. It
starts each of those services on your machine behind its own replay proxies. A call from one
service to another goes live to the local app of the callee. Every other call (Postgres, MySQL,
MongoDB, Redis, third-party HTTP) replays from the captures, with `upstream_sockets` at 0. The
report has one line per service:

```text
trace 4bf92f35...: still_fails (2 services, upstream_sockets 0)
client -> gateway: 500 -> still_fails
gateway -> billing: 500 -> still_fails
```

After a fix in billing only, the lines become `200 -> fixed`. `reproit keep <trace_id>` stores
the captures in `.reproit/checks/trace-<trace_id>/`, each sealed with its service's key, and
`reproit check` replays kept traces with kept captures. Commit `.reproit/system.toml` with them.

Shared databases: when service A writes a row that service B then reads, replay does not carry
A's write to B. B's read stays pinned to the reply that B recorded, also after a fix in A. To
give B a different read, use `--answer` with the key of B's call.

### Tail capture: the service that answered 200

A service can return bad data with a 200, and the next service in the trace fails on it. That
service has no failure of its own, so it has no capture. Set `[trace] tail_capture_secs` (default
0, off, at most 300) in that service. Its recorder then keeps each traced 2xx request in memory
for that many seconds, in at most `[trace] tail_buffer_mb` (default 32, 1 to 1024). Nothing is
redacted, encrypted, or written until a failure elsewhere in the trace asks for it. Then the
service writes those requests as `success` captures with their response, and `reproit trace`
replays the whole trace offline.

```toml
[trace]
tail_capture_secs = 30
tail_buffer_mb = 32
```

The failing service writes its capture, and that write signals the trace ID to the others:

- Local sink: an empty file `.flush-<trace_id>` in the sink folder, pruned after 60 seconds.
  The services must use the same sink folder (`[sink] path`), or the signal does not arrive.
  Each service still reads only the captures that its own key opens.
- Cloud sink: `GET /v1/traces/flushes`, see [docs/protocol.md](docs/protocol.md#tail-capture).
- S3 sink: no signal. The buffer only expires, and nothing is flushed.

A flush reaches only the requests that are still in the buffer, so the window must be longer
than the longest request chain. Tail capture costs memory only: the bound is the byte cap.

[docs/demo.md](docs/demo.md) is a 3-minute run of a Stripe webhook outage across a Node.js and a
Python service.

## Notifications

`reproit proxy` can post each new capture to Slack, Linear, or Jira. Add the targets you want
to `.reproit/config.toml`. Secrets stay in environment variables: the config holds only their
names.

```toml
[notify]
slack_webhook_env = "SLACK_WEBHOOK_URL"   # the Slack incoming webhook URL is itself a secret

[notify.linear]
api_key_env = "LINEAR_API_KEY"
team_id = "your-team-id"

[notify.jira]
url = "https://your-site.atlassian.net"
project = "OPS"
email = "bot@example.com"
token_env = "JIRA_TOKEN"
```

A notice holds the method, path, status, and redacted error, and the command `reproit <id>`.
It never holds request bodies or headers. A failed post never stops recording.

A failure loop sends one notice, not one per request. After a notice, failures with the same
method, path (without the query), status, error kind, and `reproit.assert` reason send no
notice for `[notify] cooldown_secs` (default 300, at most one week). The exit stats count them in
`notify_suppressed`.

An outage writes one capture per failure shape, not one per request. After a capture, failures
with the same method, path (without the query), status, error kind, and `reproit.assert`
reason write no capture for `[record] cooldown_secs` (default 60, at most one week). This keeps
an outage storm from filling the disk, the bucket, and Cloud. Set it to 0 to capture every
failure. The exit stats count the skipped failures in `record.suppressed_duplicates`, so no
failure is dropped without a count.

Health probes open no op and write no capture. `[record] ignore_paths` lists their paths
(exact match, no query). The default is `/health`, `/healthz`, `/ready`, `/readyz`, `/livez`, and
`/metrics`. An empty list tracks every request. The exit stats count them in
`record.ignored_requests`.

```toml
[record]
cooldown_secs = 60
ignore_paths = ["/health", "/healthz", "/ready", "/readyz", "/livez", "/metrics"]
```

## Store quota

`[store] max_bytes` (default 536870912, at least 1048576) caps the local capture folder
(`[sink] path`) and the Cloud cache `.reproit/cache`. After each write, the oldest files go until
the folder fits, and the exit stats count them in `record.evicted`. Kept checks are never touched.

```toml
[store]
max_bytes = 536870912
```

## Authored captures

`reproit create` makes a capture from a JSON spec, for a failure that was never recorded (a bug
report, a test case, a fuzzed input). It is sealed only after replay reproduces the failure
offline, so an authored capture is never a guess:

```json
{
  "request": {"method": "POST", "path": "/checkout",
              "headers": {"content-type": "application/json"}, "body": {"amount": 1000}},
  "calls": {"pg:select:3fa2c4e1b0d9": {"columns": ["id", "coupon"], "rows": [[7, null]]}},
  "clock": 1765800000000,
  "env": {"REGION": "eu"},
  "auth_claims": {"sub": "42"},
  "service": "shop",
  "expect_failure": {"status": 500, "error_kind": "KeyError"}
}
```

Only `request` is required. `calls` maps call keys to replies in the `--answer` file shapes
(HTTP, Postgres, MySQL, MongoDB, Redis, see [docs/answers.md](docs/answers.md)). `clock` and
`auth_claims` take one value or a list in read order. Without `expect_failure`, a failure is a
status of 500 or more, or an unhandled exception. `create` replays the spec against the app:

- `diverged` (exit 3): the app made a call that `calls` does not answer. The output names the
  call key and gives a reply to fill in. Add it and run `create` again.
- The app does not fail: `create` refuses with `error: authored capsule did not reproduce a
  failure` (exit 2) and writes nothing.
- `still_fails` with `upstream_sockets` 0: `create` seals a normal capture with
  `origin = "authored"`, writes it to the sink (Cloud shows an "authored" badge), and prints
  `reproit <id>`. From there it replays, keeps, and checks like a recorded capture.

### Success checks

A success check keeps a happy path working. `reproit create spec.json --success --name
checkout-happy-path` (or `"success": true` in the spec, or `success: true` for the MCP `create`
tool) runs the same offline replay. It seals the capture with `kind = "success"` only when the
app answers 2xx with no failed `reproit.assert` and `upstream_sockets` is 0. Any other answer is
refused (exit 2) and nothing is written. `diverged` works as for a bug capture.

`reproit <id>` on a success check gives `pass` (exit 0) while the app answers 2xx with no failed
assert, and `regression` (exit 1) on a failure, a non-2xx status, or a failed assert.
`reproit keep <id>` keeps a passing success check at once. `reproit list` and `reproit check`
put `[bug]` or `[success]` before `name (id)`, for example
`PASS [success] checkout-happy-path (f-...)`. `reproit list --success` shows only success
checks. Cloud opens no ticket when a success check is created. It notifies Slack, Linear, and
Jira only when a kept success check reports `regression`.

#### Sampled success capture and behavioral diffing

Set `[record] sample_success_cooldown_secs` (default 0, off, for example 3600) and the recorder
keeps one successful response per method, path, and status in that time, as a `kind = "success"`
capture with its redacted response and all its calls. Keep it with `reproit keep <id>`. After
that, `reproit check` replays it and compares the replayed response with the recorded one: the
status, the JSON fields (`$.total_cents: recorded 2900, replayed 290`) or the exact text, and
the recorded writes (SQL INSERT, UPDATE, DELETE, mutating Redis commands, HTTP POST, PUT, PATCH,
DELETE, MongoDB writes) that the app no longer makes. Any difference is a `regression`. Skip
fields that change on each run with `[check] ignore_response_fields = ["$.created_at"]`.
`reproit <id> --diff` and `reproit check --diff` show the same diff for a bug capture. All
values shown are masked. In CI, add `reproit check --markdown >> "$GITHUB_STEP_SUMMARY"` for a
pull request summary.

Postgres answers send typed columns (`int4`, `int8`, `float8`, `bool`, `text`, `jsonb`) in
the text or binary format that the driver asks for. See
[docs/answers.md](docs/answers.md#column-types).

## Repro It Cloud

With the cloud sink, a team shares captures through Repro It Cloud. Cloud groups failures,
opens Slack, Linear, and Jira tickets, and closes them when a kept check passes on `main`.

```toml
[sink]
kind = "cloud"
cloud_url = "https://cloud.reproit.com"   # the default
api_key_env = "REPROIT_API_KEY"           # the default: an org API key from Cloud settings
```

- Record: `reproit proxy` seals each capture with the local key, writes it to `.reproit/cache/`,
  gets a presigned upload URL (`POST /v1/captures/upload-url`), and puts the sealed blob
  straight into the org bucket. Then it posts only redacted metadata (`POST /v1/captures`):
  method and path without the query, status, error kind, message, and frame, with the
  built-in secret patterns masked. No header, body, call, or key goes to Cloud. A Cloud or
  network error fails open: the app request is not changed, the capture stays in the cache,
  and the exit stats count a `sink_errors`.
- Read: `reproit list`, `reproit <id>`, `reproit trace <id>`, and `reproit keep <id>` list
  captures with `GET /v1/captures` and get blobs with `GET /v1/captures/{id}/download-url`.
  Blobs are cached in `.reproit/cache/`, so a folder with no captures can replay any capture of
  the org. It needs the same capture key (`REPROIT_KEY`).
- Check: `reproit check` with the cloud sink, or `reproit check --report` with any sink, posts
  the commit, the branch (from git, or the GitHub Actions variables on a detached HEAD), and each
  result to `POST /v1/checks/report`. A failed report prints a warning and does not change the
  result.
- `reproit create` posts `origin = "authored"` with the metadata. `reproit remove <id>` deletes
  the capture in Cloud (`DELETE /v1/captures/{id}`: the row, the blob, and its count in the
  failure group) and in the local cache.
- `reproit init --cloud [URL]` sets `[sink]` to the cloud sink (default URL
  `https://cloud.reproit.com`) and prints the next step: set `REPROIT_API_KEY`.

## CI

`.github/workflows/reproit-check.yml` has two jobs. `ci` runs `./scripts/ci.sh`, the checks of
this repository. `check` runs `reproit check` when the repository has `.reproit/checks`. Copy it
into an app repository and set the repository secret `REPROIT_KEY`.

Two smaller templates install the CLI with `cargo install --git` (no release archive exists yet):

- [docs/ci-github-actions.yml](docs/ci-github-actions.yml): per-service check on each pull
  request. It runs `reproit check --report`.
- [docs/ci-fusion-github-actions.yml](docs/ci-fusion-github-actions.yml): multi-repo check in the
  system repository. A service repository starts it with `repository_dispatch`. It checks out
  each service of `.reproit/system.toml` and replays offline, so it needs no database service.

## Claude Code

The MCP server has the tools `list`, `replay`, `keep`, `check`, `trace` (one trace across
services, with optional `services` and `answers`), and `create` (an inline spec, with the same
gate as `reproit create`). `replay`, `check`, and `trace` take an optional `values` object
(`{"opt_enabled": false}`), the same as `--value`.

```sh
claude mcp add reproit -- reproit mcp
```

Or add this to `.mcp.json` in the project:

```json
{"mcpServers": {"reproit": {"command": "reproit", "args": ["mcp"]}}}
```

### Agent skill

[skill/reproit](skill/reproit/SKILL.md) teaches an agent to reproduce and fix bugs, write bug
capsules, and write success checks with these tools. Copy the folder to `.claude/skills/reproit`
(project) or `~/.claude/skills/reproit` (all projects).

## Codex

Add this to `~/.codex/config.toml`:

```toml
[mcp_servers.reproit]
command = "reproit"
args = ["mcp"]
```

### Agent skill

Copy [skill/reproit](skill/reproit/SKILL.md) to `~/.codex/skills/reproit`, or point to its
`SKILL.md` from `AGENTS.md`.

## Layout

| Path | Contents |
|---|---|
| `crates/record` | Capture schema, call keys, answers, control messages, strict validation |
| `crates/proxy` | Postgres v3, Redis RESP2/3, MySQL, MongoDB `OP_MSG`, HTTP/1.1 and CONNECT proxies (`WireProxy` trait) |
| `crates/engine` | Control server, capture assembly, matcher, redaction, sealing, local, S3, and Cloud sinks |
| `crates/cli` | The `reproit` binary |
| `sdk/*` | The four shims, each with unit tests and one end-to-end golden test |
| `scripts` | `ci.sh` (every check), `e2e-services.sh` (test Postgres and Redis), `latency.py`, `loc.sh` |
| `examples/node`, `examples/python`, `examples/rust`, `examples/dotnet` | One starter app per language with the shim wiring: middleware or layer, DB and outbound tagging, `assert` |
| `examples/multi-service` | Two services (Node.js and Python) for the trace demo and its golden test |
| `docs` | `protocol.md` (the contract), `demo.md`, `real-world-validation.md` (a real upstream fix: still_fails, then fixed) |

## Checks

`./scripts/ci.sh` runs every check and stops at the first failure:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings   # unsafe_code forbid, all + pedantic deny
cargo test --workspace                                  # includes the Rust e2e golden test
(cd sdk/node && npm ci && npm test)
(cd sdk/python && uv run ruff check . && uv run ruff format --check . \
  && uv run mypy --strict && uv run pytest -q)
(cd sdk/dotnet && dotnet format Reproit.sln --verify-no-changes \
  && dotnet build Reproit.sln -warnaserror && dotnet test Reproit.Tests)
examples/multi-service/demo.sh                          # golden test of trace replay
scripts/loc.sh --check                                  # size limits
```

Each SDK's golden test records a real failing request against a real Postgres, a real Redis,
and a local HTTP server. It then stops all three and checks this sequence: offline replay gives
`still_fails` with 0 upstream sockets, the fix gives `fixed`, `keep` succeeds, `check` gives
`PASS`, and after the fix is reverted, `check` gives `REGRESSION`.

`demo.sh` runs the same sequence for a trace: two services in separate folders record a
cascading 500 over a real Postgres, a real Redis, and a local HTTP server. With all three
stopped, the trace gives `still_fails` with 0 upstream sockets. A fix in the second service only
gives `fixed`, `keep` and `check` pass, and after the fix is reverted, `check` gives
`REGRESSION`.

The MySQL and MongoDB live tests start `mysql:8.4` and `mongo:8.0.4` in Docker, with host ports
that Docker picks, and stop them at the end. The upstream TLS tests put a TLS terminator with a
test CA in front of a real Postgres and Redis. The crash test SIGKILLs the app during a request,
then checks that offline replay gives `still_fails` and that the fix gives `fixed`.

## Size

`scripts/loc.sh` counts the physical lines of `.rs`, `.ts`, `.py`, and `.cs` files. It does not
count examples, build output, or dependencies. Limits: production at most 18,113, tests at most
10,648, total at most 28,761, and no source file over 500 lines. `scripts/loc.sh --check` fails
when one is broken.

| Component | Production | Tests | Total |
|---|---:|---:|---:|
| crates/record | 1490 | 461 | 1951 |
| crates/proxy | 4826 | 2643 | 7469 |
| crates/engine | 3296 | 2132 | 5428 |
| crates/cli | 4737 | 1593 | 6330 |
| sdk/node | 1059 | 1032 | 2091 |
| sdk/python | 963 | 979 | 1942 |
| sdk/rust | 758 | 980 | 1738 |
| sdk/dotnet | 772 | 828 | 1600 |
| scripts | 212 | 0 | 212 |
| **Total** | **18113** | **10648** | **28761** |

## Record-mode overhead

`uv run scripts/latency.py --calls 2000` builds the release binary, then starts a real Postgres
17 and Redis 8, a local HTTP server, and `reproit proxy`. It acts as a shim: it opens an
operation on the control socket, so each proxied call takes the full record path. It then times
each call direct and through the proxy, alternating the two. Results are microseconds over
loopback, 2,000 calls per protocol after 100 warmup calls.

Quiet host: AMD Ryzen AI Max+ 395, Linux, in a `postgres:17` container (Postgres 17.12, Redis
8.0.2) limited to 16 CPUs, host load average near 4 on 32 threads.

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Direct p99 | Proxied p99 | Overhead p99 |
|---|---:|---:|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 61 | 73 | +12 | 130 | 194 | +64 |
| Redis (`GET`) | 46 | 52 | +6 | 136 | 175 | +39 |
| HTTP (`GET`, 13-byte body) | 143 | 273 | +130 | 278 | 480 | +202 |

M1 Ultra Mac, while other apps kept the load average near 9. The load raises the p99 of direct
and proxied calls alike.

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Direct p99 | Proxied p99 | Overhead p99 |
|---|---:|---:|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 57 | 88 | +31 | 152 | 200 | +48 |
| Redis (`GET`) | 149 | 174 | +26 | 300 | 351 | +50 |
| HTTP (`GET`, 13-byte body) | 108 | 282 | +174 | 234 | 526 | +291 |

The HTTP proxy opens a new upstream connection for each request. It never sends a request
twice on a reused connection. Most of the HTTP overhead is that connect. The script does not
measure the MySQL and MongoDB proxies.

## Limits

- Scope: Repro It captures request and I/O boundaries, plus any values that an app passes to a
  record hook (`recordValue`, `record_value`, `RecordValue`), and it replays them in a fresh
  process. It does not reproduce uncaptured in-process state, such as multi-request heap
  corruption or thread data races.
- Attribution: when requests overlap, an untagged call makes them ambiguous and they write no
  capture. Redis pipelines, `MULTI`, and pub/sub are never tagged. See
  [Attribution](#attribution) for the taggers.
- Not supported: Postgres COPY, Redis pub/sub and push frames, HTTP/2, and WebSocket. A
  connection that uses one of these is relayed without recording.
- TLS to upstream Postgres (`sslmode=require` or stricter), Redis (`rediss://`), MySQL
  (`ssl-mode=REQUIRED` or stricter), and MongoDB (`tls=true`) uses the system roots. The app
  side stays plaintext on loopback. For a private CA, set
  `[proxy] upstream_ca = "path/to/ca.pem"`. The HTTP proxy trusts that CA too for HTTPS
  upstreams. Client certificates are not supported. A missing, unreadable, or empty
  `upstream_ca` file stops `reproit proxy` at start with an error.
- Connection cap: the HTTP proxy records 512 connections at once. A connection over the cap is
  relayed without recording (it is not dropped), `fail_open` in the proxy stats counts it, and
  stderr gets a warning at most every 10 seconds. Over 4,096 extra connections, the proxy
  closes the new ones.
- Idle connections: a proxied connection (tunnel or database) that moves no byte in either
  direction for `[proxy] idle_timeout_secs` (default 300, 1 to 604800) is closed on both sides.
- MySQL: `COM_QUERY` and prepared statements are recorded. `LOAD DATA LOCAL`, cursors,
  `COM_CHANGE_USER`, long data, and packets of 4 MiB or more are relayed without recording.
  With upstream TLS, a `caching_sha2_password` login works only when the server has the
  password in its cache (fast authentication): the full exchange needs the app to send the
  password in clear text, and it does not do that to a plaintext proxy.
- Redaction: database, cache, and MongoDB wire bytes and binary bodies are not changed, because
  drivers parse their lengths. A token that a database reply holds stays there, encrypted.
  Secrets that the app reads from its own config stay exact in keyed call fields, because
  replay sends them again. A lookup by a value derived from the token (for example its hash)
  gives `diverged` in replay. Placeholders cover secrets of 8 characters or more in other
  text. A shorter secret is replaced only where it was found. Notices never hold headers or
  bodies.
- Postgres: a prepare that the client flushes and waits on before Sync (asyncpg) is recorded
  and replayed as its own call. A client that sends Flush after Bind or Execute and then waits
  (for example `pg-cursor`) is not served in replay.
- Lazy setup: calls that an app makes on its first request only, such as the setup queries of a
  SQLAlchemy pool that connects lazily, belong to that first request. A capture of a later
  request does not hold them, and its replay gives `diverged` on the first of them. Calls made
  before the first request go to `boot` and replay for every capture.
- MongoDB: one host per URL (no `mongodb+srv://`, no host list). The app gets
  `directConnection=true`. Compression, exhaust cursors, and messages over 4 MiB are relayed
  without recording. Replay does not log in, so X.509 and AWS logins are not supported.
- Trace replay:
  - It takes one capture per service in a trace. A trace in which one service failed twice (for
    example after a retry) is refused with a message.
  - A hop is found by the recorded `host` header of the callee's capture. Hops are plain HTTP/1.1
    through the caller's HTTP proxy. gRPC, HTTP/2, and message queues between services are not
    followed: such a call replays from the caller's capture.
  - A service that did not fail in production has no capture, so its reply comes from the
    caller's capture and a change in it does not show.
  - To find a trace, `reproit trace` opens the newest 10,000 captures of each sink. With an S3
    sink that is one read per capture. With the cloud sink it is the newest 200 captures of the
    org, each downloaded once into the cache.
  - The services run on one machine. Each needs its key there (`.reproit/local.key` of its
    project, or one `REPROIT_KEY` for all).
- A fix that makes the replayed request take a new path with new calls gives `diverged` for
  the first new call. Give its reply with `--answer`.
- Jobs: replay waits up to `[app] request_timeout_ms` for the app to reach `runOp` with the
  recorded name. A Rust job that panics sends no `end`, so it is recorded only if the process
  ends with it (`process_crashed`).
- `captureNow` writes the capture when the op ends, not at the moment of the call.
- Excluded by design: seeded database replay, on-disk crash journals, SQL-AST
  redaction, card-number detection, source rewriting, lockfile scanning, and native SDK
  packages.

## License

The `reproit` binary and the crates in `crates/` are under the Elastic License 2.0 (`Elastic-2.0`, [LICENSE](LICENSE)). The four shims in `sdk/` are under the MIT license
(`sdk/*/LICENSE`), so apps can embed them freely.
