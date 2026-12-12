# Repro It

Repro It records the failures of a web server in production and replays them
on your machine or in CI, so you can fix a bug and prove the fix with the
real request.

The SDK in your server records each request with every input from outside the
process: database rows, cache replies, HTTP responses, the clock, randomness,
and secret crypto results. A failure becomes a redacted, encrypted capture in
your own bucket. `reproit <id>` replays it against your current code with no
network, database, or secrets, and tells you `still_fails` or `fixed`.

You learn six commands: `init`, `bugs`, `<id>`, `keep`, `check`, and `remove`.

## Install

```sh
npm install @reproit/sdk      # Node.js 22.18+ app (Express, Fastify)
npm install -g @reproit/sdk   # Python or Rust app, or the quickstart: `reproit`
```

In a Node.js app, run the CLI as `npx -p @reproit/sdk reproit <command>`.
Never use `npx reproit`: without the app's `node_modules`, npx fetches the
unscoped `reproit` package, which is not ours. Run it in the app folder after
`npm ci` to get the CLI of the lockfile. In a folder or CI job without the
install, npx gets the newest `@reproit/sdk` from your registry. In this
README, `reproit <command>` means this command in a Node.js app.

npm ships the `reproit` command for Linux, macOS, and Windows, with no Rust
toolchain. `reproit --version` names the build. Until the first release is on
npm, add `--registry <url>` with your team's registry. A Rust app gets the
`reproit` crate at the version of the CLI: `reproit init` adds it to
`Cargo.toml`. Until it is on crates.io, add your team's cargo registry to
`.cargo/config.toml` in the app, and commit the file:

```toml
[registries.reproit]
index = "sparse+https://<registry>/api/v1/crates/"
[patch.crates-io]
reproit = { version = "<version>", registry = "reproit" }
```

`reproit init` also sets `AWS_LC_SYS_NO_JITTER_ENTROPY = "1"` in the `[env]`
table of that file. Without it, the crypto library of the crate aborts the app
now and then on some machines, such as a Windows VM, at its first random bytes.

## Quickstart

This loop needs no cloud: `examples/quickstart`, Postgres in Docker, and a
`dir` sink. With Rust, Docker, and `reproit`, run in a clone of this repository:

<!-- quickstart -->
```sh
cd examples/quickstart
docker compose up -d --wait          # Postgres on a free local port
export DATABASE_URL="postgres://postgres:quickstart@$(docker compose port db 5432)/postgres"
# Writes the sink and a public key in reproit.toml. Writes the private key
# and the mask key to files that only you can read, and prints only their
# paths, never a key. reproit reads the private key file. The app records
# only with the mask key: the line REPROIT_REDACT_KEY_FILE=<path> names its
# file, also in a second run.
reproit init --yes --sink "dir://$PWD/captures" | tee init.log
export "$(grep '^REPROIT_REDACT_KEY_FILE=' init.log)"
cargo build -q -p quickstart
../../target/debug/quickstart &
# Waits up to 30 s until the app listens. No request reaches it before then.
curl -sw "\n" --retry 30 --retry-delay 1 --retry-connrefused \
  --json '{"code":"SAVE10","amount":100}' localhost:8080/price \
  || { echo "the app did not answer on port 8080 in 30 s" >&2; false; }
curl -sSw "\n" --json '{"code":"LEGACY","amount":100}' localhost:8080/price   # no discount: a panic, 500
kill $! && wait $!
```

`reproit bugs` lists the failure groups. `reproit <id>` replays a capture
against your current code, with no database. It prints `still_fails (recorded)`,
and the field that separates the failure from the success: `discount` is `null`.

```sh
reproit bugs
id="$(reproit bugs --captures --label failure | awk 'NR == 1 { print $1 }')"
reproit "$id"
```
<!-- quickstart-expect still_fails -->

Fix the bug in one line, and replay until it prints `fixed (recorded)`. `keep`
masks the capture again, shrinks it, scans it for secrets, and writes
`reproit/kept/<id>.json` to commit with the fix. `check` replays the kept
checks with no sink and no key, also in CI. It exits with 1 when a verdict
fails, and with 2 when a check cannot run or there is no kept check. In your
own app, `reproit init` writes `.github/workflows/reproit-check.yml`, a GitHub
Actions job that runs `check` on each push and pull request. It needs no
secret.

```sh
perl -pi -e 's/discount\.unwrap\(\)/discount.unwrap_or(0)/' src/main.rs
reproit "$id"
reproit keep "$id"
reproit check
docker compose down
```
<!-- quickstart-expect fixed -->
<!-- /quickstart -->

## Add the SDK

In your own app, `reproit init` shows these edits and makes them when you
confirm. `init` never prints a key. It writes the private key and the mask
key to files in your user config folder, which only you can read, and prints
their paths. `reproit` reads `REPROIT_PRIVATE_KEY` first, then the private
key file. For CI, copy that file into a CI secret. Never give the private key
to the server: the SDK warns when the app has it.

The mask key is the one secret of the server. Copy its file into the server's
secret store, with no copy in a log. The app reads `REPROIT_REDACT_KEY`, or
the file that `REPROIT_REDACT_KEY_FILE` names, such as a mounted secret.
Set only one of the two.

```sh
keys="$HOME/.config/reproit/keys"
gh secret set REPROIT_PRIVATE_KEY < "$keys/<project>-<hash>.key"
gh secret set REPROIT_REDACT_KEY < "$keys/<project>-<hash>.redact-key"
kubectl create secret generic reproit --from-file=redact-key="$keys/<project>-<hash>.redact-key"
```

The folder is `~/.config/reproit/keys` on Linux (or `$XDG_CONFIG_HOME`),
`~/Library/Application Support/reproit/keys` on macOS, and
`%APPDATA%\reproit\keys` on Windows. Recording stays off without a valid
mask key of 32 or more bytes. `reproit init --check` fails on unhooked I/O
and when the mask key in its environment is not valid.

**Node.js.** Import the SDK first in your entry file, and add the middleware
right after you create the app, before any body parser:

```ts
import "@reproit/sdk/register";
import * as reproit from "@reproit/sdk";
const app = Fastify();
await app.register(reproit.fastify);   // Express: app.use(reproit.express());
```

Prisma must use the `pg` driver adapter (`@prisma/adapter-pg`). When a hooked
library changes so that the SDK cannot patch it, the app runs unchanged, the
SDK logs one warning, and the captures are marked `incomplete`.

**Python (FastAPI, Starlette).** Add the SDK with `uv add reproit-sdk`, and
start the app through the SDK runner. It takes the uvicorn options:

```sh
python -m reproit.serve main:app --host 0.0.0.0 --port 8000
```

`init` finds the app and writes this command as `[app] start`. The wheel has
no CLI: install it from npm (see Install). Run the CLI in the environment of
the app (`uv run reproit <id>`), so that replay finds the SDK. The SDK hooks
asyncpg, psycopg, SQLAlchemy, redis-py, httpx, and PyMongo. See
`examples/todo-fastapi`.

**Rust.** Every call that leaves the process goes through a `reproit`
wrapper with the same name as the raw crate. `init` adds the dependency,
`build.rs`, `clippy.toml`, and `reproit::init!()`, and changes each call that
the clippy ban list reports. Then `cargo clippy` reports each new bypass.
`init` also adds `reproit::log::Layer` to your `tracing` subscriber. Without
the layer, `tracing::error!` makes no failure capture, and `reproit::serve`
prints one warning when it starts. `init` also makes the fmt output write
through `reproit::log::Mask`, which masks personal data in each log line. If
the subscriber has its own writer, wrap each writer that it makes in `Mask`.

| Instead of | Use |
|---|---|
| `sqlx::PgPool`, `sqlx::MySqlPool`, `query`, `query_as`, `query_scalar`, their `_with` forms, `PgArguments`, `MySqlArguments`, `Transaction`, `PoolConnection`, `PgConnection`, `MySqlConnection`, `Executor` | `reproit::sqlx::...` with the same names. `pool.begin()`, `pool.acquire()`, `conn.begin()`, `commit`, `rollback`, and statements on `&mut *tx` and `&mut *conn` work as in `sqlx`. A transaction that is dropped open rolls back. Rows stay `sqlx::postgres::PgRow` and `sqlx::mysql::MySqlRow`. |
| `redis::Client`, `redis::cmd` | `reproit::redis::Client`, `reproit::redis::cmd` |
| `reqwest::Client`, `std::env::var` | `reproit::http::Client`, `reproit::env::var` |
| `SystemTime::now`, `Instant::now`, `chrono::Utc::now` | `reproit::time::now`, `reproit::time::Instant::now`, `reproit::time::utc` |
| `tokio::time::sleep`, `interval`, `timeout` | `reproit::time::sleep`, `interval`, `timeout` |
| `rand`, `Uuid::new_v4`, `tokio::spawn` | `reproit::rand::fill`, `reproit::uuid::new_v4`, `reproit::spawn` |
| `jsonwebtoken`, `argon2` | `reproit::crypto::encode`, `decode`, `EncodingKey`, `DecodingKey`, `Argon2` |
| `axum::serve`, `tokio::net::TcpListener::bind` | `reproit::serve` (it adds `reproit::Layer`), `reproit::net::TcpListener::bind` (it binds no socket in replay) |

After `init`, the start of a server looks like this:

```rust,no_run
use tracing_subscriber::prelude::*;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    reproit::init!();
    // An error log in a request is a failure capture, also with a 200. Mask
    // masks personal data and secrets in each log line.
    tracing_subscriber::fmt()
        .with_writer(|| reproit::log::Mask(std::io::stdout()))
        .finish()
        .with(reproit::log::Layer)
        .init();
    let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
    let listener = reproit::net::TcpListener::bind("0.0.0.0:8080").await?;
    // It also takes a tokio::net::TcpListener or an address, such as "0.0.0.0:8080".
    reproit::serve(listener, app).await
}
```

## Supported libraries

CI tests each library at these versions. `reproit init` warns outside them.

<!-- compat-table:start -->
| SDK | Library | Oldest tested | Newest tested |
|---|---|---|---|
| Node.js | `@prisma/adapter-pg` (through `pg`) | 6.6.0 | 7.10.1 |
| Node.js | `argon2` | 0.44.0 | 0.45.2 |
| Node.js | `bcrypt` | 5.1.0 | 6.0.0 |
| Node.js | `express` | 5.0.0 | 5.3.0 |
| Node.js | `fastify` | 4.0.0 | 5.12.8 |
| Node.js | `ioredis` | 5.2.5 | 6.1.0 |
| Node.js | `jsonwebtoken` | 8.0.0 | 9.0.3 |
| Node.js | `mongodb` | 6.19.0 | 7.10.0 |
| Node.js | `mysql2` | 3.0.0 | 3.26.1 |
| Node.js | `pg` | 8.0.3 | 8.23.1 |
| Node.js | `pino` | 9.0.0 | 10.4.0 |
| Node.js | `redis` | 5.0.0 | 6.4.0 |
| Node.js | `winston` | 3.10.0 | 3.19.0 |
| Python | `asyncpg` | 0.29.0 | 0.32.0 |
| Python | `fastapi` | 0.115.0 | 0.167.0 |
| Python | `httpx` | 0.26.0 | 0.29.0 |
| Python | `psycopg` | 3.2.10 | 3.3.10 |
| Python | `pymongo` | 4.18.0 | 4.20.3 |
| Python | `redis` | 5.0.0 | 8.2.0 |
| Python | `sqlalchemy` | 2.0.41 | 2.0.59 |
| Python | `starlette` | 0.40.0 | 1.10.0 |
| Python | `uvicorn` | 0.30.0 | 0.56.0 |
| Rust | `argon2` | 0.5.3 | 0.5.3 |
| Rust | `axum` | 0.8.9 | 0.8.9 |
| Rust | `chrono` | 0.4.45 | 0.4.45 |
| Rust | `jsonwebtoken` | 10.4.0 | 10.4.0 |
| Rust | `redis` | 1.8.3 | 1.8.3 |
| Rust | `reqwest` | 0.13.4 | 0.13.5 |
| Rust | `sqlx` | 0.8.6 | 0.8.6 |
| Rust | `tokio` | 1.53.1 | 1.54.1 |
| Rust | `tracing-subscriber` | 0.3.0 | 0.3.23 |
| Rust | `uuid` | 1.24.0 | 1.29.3 |
<!-- compat-table:end -->

## Deploy

The SDK needs no wrapper and no sidecar. It needs a writable directory for
its journal (`REPROIT_JOURNAL_DIR`, default `.reproit/journal/`):

- **Crashes.** When a request kills the process (a panic, a segfault,
  `SIGKILL`, out of memory), the next start of the app uploads it from the
  journal. Keep the journal directory across restarts (a Docker volume, a
  Kubernetes `emptyDir`), and use a restart policy.
- **Memory.** On Linux, at 90% of the cgroup memory limit, the SDK uploads
  the requests in flight, before an out-of-memory kill.
- **Capture required.** `reproit init` writes `[capture] required = true`
  in `reproit.toml`. Then the app does not start when it cannot capture: no
  valid `REPROIT_REDACT_KEY`, no revision, no valid `[sink] public_key`, a
  config error, or no Node.js platform package. It prints one line that
  starts with `reproit: [capture] required is set` and exits with code 78,
  so the deploy fails as on any other config error. After the start, a full disk or a sink outage never
  stops the app. Set `REPROIT_MODE=off` where the app must run without
  capture, for example in unit tests.
- **Revision.** Each capture names its git commit. Without it the app runs
  and records nothing. Without `.git`, pass it at build time:
  `docker build --build-arg REPROIT_REVISION=$(git rev-parse HEAD) .`
- **Docker, Node.js.** Run `npm ci` in the image, and put `node_modules`,
  `.reproit`, `.env`, and `init.log` in `.dockerignore`. The lockfile lists
  the SDK package of each platform, so the image gets its own (x64 or arm64,
  glibc or musl). If `npm ci` waits with no output, the build cannot reach
  the registry.

  ```dockerfile
  FROM node:22-bookworm-slim
  WORKDIR /app
  COPY package.json package-lock.json ./
  RUN npm ci --omit=dev
  COPY . .
  ARG REPROIT_REVISION
  ENV REPROIT_REVISION=$REPROIT_REVISION
  CMD ["node", "server.js"]
  ```

- **Docker, Rust.** The build stage gets the crate through
  `.cargo/config.toml` (see "Install"), and the build embeds the revision.
  Copy `reproit.toml` into the runtime image: without it the app logs that
  `[sink] public_key` is not set, and captures nothing. Put `target`,
  `.reproit`, `.env`, and `init.log` in `.dockerignore`. `shop` is the
  package name.

  ```dockerfile
  FROM rust:1-bookworm AS build
  WORKDIR /app
  COPY . .
  ARG REPROIT_REVISION
  ENV REPROIT_REVISION=$REPROIT_REVISION
  RUN cargo build --release --locked && cp target/release/shop /shop

  FROM debian:bookworm-slim
  WORKDIR /app
  COPY --from=build /shop /usr/local/bin/shop
  COPY reproit.toml ./
  CMD ["shop"]
  ```

  Run it with a memory limit, so the SDK sizes its journal and reports
  memory pressure, and with the journal on a volume. Mount the mask key file
  read only, so the key is in no environment and no log. `/srv/shop/redact-key`
  is a copy of the file that init wrote, readable only by the app user. In
  Docker Compose or Kubernetes, mount the secret as a file in the same way.

  ```sh
  docker build -t shop --build-arg REPROIT_REVISION=$(git rev-parse HEAD) .
  docker run --memory 512m -v shop-journal:/app/.reproit \
    -v /srv/shop/redact-key:/run/secrets/redact-key:ro \
    -e REPROIT_REDACT_KEY_FILE=/run/secrets/redact-key shop
  ```

## Monitoring

With `[capture] required` (see "Deploy"), a start with capture off fails.
After the start the app runs on when it cannot capture, so check capture
health apart from app health. `reproit::capturing()` in Rust and
`reproit.capturing()` in Node.js return true only when the process makes
captures now: record mode is on with a valid mask key and `[sink]
public_key`, the journal is open, and the sink or the spool takes a failure.
A sink outage keeps it true, because the spool keeps the captures. A full
disk keeps it true, because captures upload and the journal has its space.
Both at once turn it false. The SDK probes the spool every 30 seconds, so
this shows before a capture is lost. The call is cheap and never fails.
Report it in a health route, but do not fail the app's health check on it:

```rust,no_run
use axum::{Json, Router, routing::get};

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true, "capturing": reproit::capturing() }))
}
let app: Router = Router::new().route("/health", get(health));
```

```ts
app.get("/health", (_req, res) => {        // Express
  res.json({ ok: true, capturing: reproit.capturing() });
});
app.get("/health", () => ({ ok: true, capturing: reproit.capturing() }));   // Fastify
```

Alert when `capturing` is false for more than a minute, and on these SDK
lines in the app log:

| Line starts with | Meaning |
|---|---|
| `reproit: [capture] required is set` | The start failed with capture off. The line gives the reason. |
| `reproit: record mode is off:` | No valid `REPROIT_REDACT_KEY` or `REPROIT_REDACT_KEY_FILE`, or no revision. Nothing is recorded. |
| `reproit: [sink] public_key is not set` | No `reproit.toml` or no key in it. Nothing is captured. |
| `reproit: cannot write the spool` | Disk full. Captures still upload, but a failed upload is dropped. It ends with `can be written again`. |
| `reproit: cannot write the journal` | Disk full at start: no crash captures until `can be written again`. |
| `reproit: uploads to the sink fail` | Sink outage. Captures wait in the spool until `uploads to the sink work again`. |
| `reproit: the spool in` ... `is full` | The outage is long: the oldest spooled captures are dropped. |
| `reproit: error:` | The Node.js SDK cannot load its platform package. Nothing is recorded. |

The spool holds at most 64 MiB per journal directory. A capture, and its
`subjects/` index for `remove --subject`, expire after
`[sink] retention_days`.

## What is captured

- A 5xx response, a thrown error, a panic, or a crash.
- An error-level log inside a request (`console.error`, pino, winston,
  `tracing::error!`), also when the app answers 200. An error log is a
  failure capture. In Rust it needs `reproit::log::Layer` in the subscriber
  (see above). `[capture] error_logs = false` turns this off.
- An assertion, for a wrong result with no error. The response does not
  change: `if (item.stock < 0) reproit.fail("stock went negative");`
- A success with a new path (route, status, and the shape of its calls).

An error group is the error type, the file and function, and the route. Each
group gives at most one capture per minute, also across crash restarts.

## Configure

```toml
[app]
start = "node server.js"            # from package.json or Cargo.toml

[sink]                              # without url: .reproit/captures/
public_key = "age1pq1..."           # written by init
url = "s3://captures/shop"          # s3://, gs://, azure://, or a path
endpoint = "http://minio:9000"      # MinIO or another S3-compatible store
retention_days = 30                 # at most 365

[redact]
fields = ["$.email", "$.password", "$.token", "$.phone"]
keep = ["$.title"]                  # left raw; also the column `title`
app_logs = "mask"                   # "raw" writes your app's log lines unmasked
[compare]
ignore = ["$.updated_at", "header:x-request-id"]   # not compared in replay
[record]
sample = 1.0                        # the part of requests to record
[capture]
required = true                     # no start with capture off (init)
```

Each sink uses the standard credentials of its platform: the AWS chain,
Google Application Default Credentials, or an Azure SAS token, key, or
managed identity. The S3 endpoint comes from `[sink] endpoint`, then
`AWS_ENDPOINT_URL_S3`, then `AWS_ENDPOINT_URL`. When your laptop reaches the
store by another address than the app, leave out `endpoint` and set
`AWS_ENDPOINT_URL_S3` for each one. A sink error names the host, the bucket,
the operation, the status, and a hint. Sink failures never stop the app:
captures wait in a spool on disk and upload later.

Record mode costs CPU for each dependency call. At `sample = 1.0`, plan on
Node.js for about 45 us per request and 55 to 75 us per call (Fastify with
`pg`, `ioredis`, and `fetch`, 2 CPUs), and on Rust for about 40 us per
request and 65 to 76 us per call. `sample = 0.1` cuts this to a third to a
half on Node.js, and to a fifth or less on Rust. A failure is always
captured, and its route then records in full for 10 minutes.

## More about replay

When your fix makes a call that the capture does not have, replay stops with
`diverged` and prints the call, its `call_key`, and the command that gives it
a result from a file:

```sh
reproit <id> --answer <call_key> paid.json   # {"ok": {"status": 200, ...}}
reproit keep <id> --answer <call_key> paid.json  # save the check with the answer
reproit keep <id> --expect 404                   # keep the status that replay must give
reproit keep <id> --expect-failure               # keep a deliberate error, such as a 503
```

An answer never replaces a recorded call. Each verdict says how it was
proven: `fixed (recorded)`, `fixed (seeded)`, or `fixed (2 answered calls)`.
`reproit <id> --set /target/effects/12/result=<json>` changes one value
before replay, with the JSON pointer of `keep --set`. `--debugger` starts
replay under a debugger, and `--rr` records it.

Some fixes end in a deliberate error, for example a 503 when a lock wait
times out. `reproit <id>` then gives `different_failure`. When the code with the bug
gave `still_fails` first, `reproit <id>` prints the `keep --expect-failure` command.
The kept check passes only while replay gives the same new failure, and
`check` marks it as `fixed (expected failure: status 503, recorded)`. The
recorded failure, or any other end, fails it.

A kept check can also hold the status that replay must give. For example, a
request gave a wrong 200 for a missing record, and the fix gives 404:
`reproit keep <id> --expect 404`. The check passes only while replay gives
404. `--expect-failure` is the same rule: it keeps the new failure that the
fix gives. A stated outcome includes its error log. When the fix answers 503
and still logs the error on purpose, `reproit <id>` says: "the status is now 503 and
the error log stayed. If both are now correct: reproit keep <id> --expect
503". The kept check then passes with the log, and a revert to the old
status fails it. `--expect 201` on a 201 with an error log that is correct
keeps it as `same`. When a crash came while a call waited with no end, such
as a lock wait, `reproit <id>` says that a fix bounds the wait: a timeout on the call,
or on the database server, such as Postgres `statement_timeout` or
`lock_timeout`, or MySQL `innodb_lock_wait_timeout`. Replay ends the call at
that deadline with the error of the server. Then keep the new result with
`reproit keep <id> --expect 503`. A request that its client dropped while a
call waited is a failure too, and it is fixed and kept the same way. A request that retried past 1,024
dependency calls is recorded up to that limit. Replay runs it to there, so a
fix that stops the retries sooner can be kept the same way. A fix that goes
past the limit gives `incomplete`.

When the fix changes a database or cache call (an atomic update for a race, a
cache invalidation), `check` and `keep` use seeded replay: a temporary
Postgres or MySQL (`mysql:8.4`) and Redis in Docker or Podman with the rows
that the capture read, marked `(seeded)`. The Docker daemon must run
on the same machine as the CLI. A capture seeds the SQL system of
its failing request. A capture with MongoDB calls also gets a temporary
MongoDB (`mongo:8`, or `mongo:7` where 8 does not start) with the
documents that the capture read, by `_id`.
Concurrent requests run again in their recorded order, 20 times.
`reproit check --seeded <id>` forces it: before a fix it must give
`still_fails`. Set `[seeded] migrate` when the app does not create its tables
or indexes at startup: it gets `DATABASE_URL`, and `MONGODB_URL` for
MongoDB. Without Docker, set `REPROIT_SEEDED_POSTGRES_BIN` or
`REPROIT_SEEDED_MYSQL_BIN` (a directory with `mysqld`, `mysql`, `mysqldump`,
and `mysqladmin`), `REPROIT_SEEDED_REDIS_SERVER`, and for MongoDB
`REPROIT_SEEDED_MONGODB_BIN` (a directory with `mongod` and `mongosh`). A
changed MongoDB read is proven only when it filters by `_id`, or when the
capture read the whole collection.

`diverged`, and `incomplete` (seeded replay could read rows that the capture
never read), prove nothing, so `check` always fails on them. After an API
change, a check whose input the new code rejects is `stale`: port it with
`reproit keep <id> --route /todos=/tasks` or `--set <json pointer>=<json>`.

## What leaves your server

**On disk:** the journal (one file per process, `[capture] journal_mib`) holds
the requests in flight and the most recent finished ones, for crash captures.
The spool holds captures that could not upload yet. Both hold only redacted,
encrypted data that only the app user can read. The journal is deleted after
a clean exit. When the disk is full, the journal keeps its space, the spool
stops, the SDK logs one warning, and the app runs on.

**Uploaded, only to your sink:** a capture of each failure, crash, and success
with a new path. It holds the request, the response, each dependency call
with its result, the clock and random values, the environment values the app
read, and up to 64 recent earlier requests of the same process, so that
replay rebuilds the app's memory state. Thus one person's data can be in the
captures of later requests from other people. The SDK seals each
capture to `[sink] public_key` (age, with the post-quantum ML-KEM-768 and
X25519 recipient), so only the private key opens it. Without the key, a
reader of the bucket sees only object names, sizes, and times. To rotate, run
`reproit init --rotate-key`. It writes a new key file with the new key and the
old keys, and removes the old file. Copy the new file into the CI secret
again. Remove an old key from the file when its captures expire. The mask key
does not change, so old masks still match. Its file moves beside the new key
file: point `REPROIT_REDACT_KEY_FILE` or a mount at the new path that init
prints.

**Redaction** runs before anything is written or sent. Every string in
requests, responses, dependency calls, and database rows gets a keyed mask,
unless it is clearly not personal data: a token of at most 32 characters of
`[A-Za-z0-9_.-]`, an ISO date or time, or a UUID. Numbers, booleans, and
null stay raw. `[redact] keep` keeps more strings raw by JSON path or SQL
column. A kept value still gets every rule below, so `keep` never unmasks
an email, a card, a secret, or a person field. The rules also replace with a
keyed mask: credential headers and `[redact] headers`, each value under a
secret name (`password`, `token`, `secret`, `api_key`, `cvv`, and similar),
the `[redact] fields`, environment values with a secret name or a secret
shape (credentials in a URL, a token format, a high-entropy string), connection
URL passwords, signed
tokens, password hashes, and in any text, also URL-encoded: emails, phone
numbers, US Social Security numbers, and card numbers (13 to 19 digits that
pass the Luhn check, so about 1 in 10 long IDs is masked too). The same value
gets the same mask everywhere, so replay still matches. Person fields are
masked too: names (`first_name`, `customer_name`), addresses
(`shipping_address`, `zip`), and birth dates (`dob`). Add a
`[redact] fields` rule for other personal data. `keep` refuses a check
that still holds an email, a card, a token, or a key, and lists each stored
field for your review.

**Your app's own logs** leave the server through your log shipper, not
through Repro It. The SDK masks personal data and secrets in each line that
pino, winston, `console`, or the Rust `tracing` fmt output (through
`reproit::log::Mask`) writes: emails, phone numbers, SSNs, cards, known token
formats, URL passwords, the token after `Bearer`, and the values of secret and
person fields. Each other field value (a JSON field, or `name=value` in text)
is masked as a capture value is: numbers, dates, IDs, short codes, and your
`[redact] keep` names stay. The words of the message stay, so the log stays
readable. A masked value has the mask that the captures have, so a log line
leads to its capture. Lines are masked also when recording is off because the
redaction key is missing. `[redact] app_logs = "raw"` turns this off, and so
does `REPROIT_MODE=off`. Other output, such as `println!` or
`process.stdout.write`, is not masked. A name in the message words stays, so
keep your usual log redaction too.

**Retention and deletion.** A capture expires after `retention_days`. For
`s3` and `gcs`, `init` sets the bucket lifecycle rule. For `azure` it prints
the rule and the `az` command. For a `dir` sink, the app deletes expired
captures at startup. The `subjects/` index expires with the captures. Keys and
sink access: [docs/security.md](docs/security.md).
`reproit remove <id>` deletes one capture, also one that the CLI cannot read,
and `reproit remove <id> --reason <text>` deletes a kept check. When a capture
cannot be read, `bugs` lists the others and prints the reason and this
command for it.
`reproit remove --subject alice@corp.io --dry-run` lists every capture and
kept check that holds a person's masked value, also when it is only in an
earlier request of another capture, and without `--dry-run` deletes them.
The value can be a `[redact] fields` value, a person field value in any
case, an email, or a phone number in any format, such as
`+1 212 555 0199` or `(212) 555-0199`.
It needs the server's mask key: set `REPROIT_REDACT_KEY_FILE` to its file.

## Limits

| Limit | Value |
|---|---|
| Request or response body | 256 KiB |
| Dependency calls per request | 1,024 |
| Earlier requests in a capture | 64, at most 4 MiB |
| Capture file | 8 MiB |
| Captures per error group | 1 per minute |
| Upload buffer per process | 16 captures, 32 MiB, 3 retries |
| Spool on disk | 64 MiB |
| Journal per process | 256 MiB, 16 MiB to 16 GiB, at most 1/8 of the memory limit |
| Drain of uploads at `SIGTERM` | 5 seconds |
| Capture retention | 30 days, at most 365 |
| Expired captures and index objects a `dir` sink deletes at one start | 10,000 |
| Routes that record in full after an unsampled failure | 64, for 10 minutes |
| Seeded replay | 10,000 rows, 20 runs, 120 seconds |
| A `stale` check fails after | 50 commits |

`reproit <command> --help` lists every option, and `reproit mcp` serves the
same commands to agents. The design is in [docs/design.md](docs/design.md),
and the reasons behind it are in [docs/decisions.md](docs/decisions.md).
