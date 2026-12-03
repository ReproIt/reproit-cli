# Repro It

Repro It records the failures of a web server in production and replays them
on your machine or in CI, so you can fix a bug and prove the fix with the
real request.

The SDK in your server records each request with every input from outside
the process: database rows, cache replies, HTTP responses, the clock,
randomness, and secret crypto results. A failure becomes a redacted capture.
`reproit check` runs your current code against that capture with no network,
database, or secrets, and tells you `still_fails` or `fixed`.

## Install

Node.js 22.18 or later:

```sh
npm install @reproit/sdk
npx reproit init
```

npm installs the engine and the `reproit` command for your platform only
(Linux x64 and arm64 with glibc or musl, macOS x64 and arm64, Windows x64),
so no Rust toolchain is needed. They come in an optional dependency,
`@reproit/sdk-<platform>`, of about 16 to 19 MiB. If you install with
`--omit=optional`, or copy `node_modules` from another platform, the app
still starts and runs, but nothing is recorded. The SDK prints one warning
that names the missing package. Run `npm install --include=optional` to fix
it. `reproit run -- <command>` starts the command with no supervisor, and
the SDK in the app prints the one warning. Other `reproit` commands need the
package and stop with the same message.
Until the first release is on npm, install from the registry that your team
was given: `npm install @reproit/sdk --registry <url>`.

Rust. The crate is not on crates.io yet:

```toml
[dependencies]
reproit = { git = "https://github.com/ReproIt/reproit-cli" }
```

```sh
cargo install --git https://github.com/ReproIt/reproit-cli reproit-cli
reproit init
```

`reproit init` writes `reproit.toml` with the start command from
`package.json` or `Cargo.toml`, and a new key pair: the public key goes in
`[sink] public_key`, and the private key is printed one time only (see
"Sealed captures"). For Node.js it adds the register import and the
middleware to your entry file. For Rust it makes the code edits (see "Rust
(Axum)"). `reproit init --check` then lists each dependency as hooked,
outside the tested versions, or not hooked, and tests the sink and the key.
It exits non-zero when a dependency does I/O that Repro It does not record,
or when the sink fails, so you can run it in CI. It also warns about each
file read in your app code outside tests, with its file and line, for
example `warning: src/server.js:12: readFileSync reads a file`. Replay does
not record file reads, so a secret or a config value read from a file is
not in the capture. Read it from an environment variable, or ship the file
with the app. A file read does not make the check fail.

## First capture

This walks one Express app from install to a check in CI. Each step shows
the output to expect. Rust works the same way with `reproit` in place of
`npx reproit`.

1. Install and set up. The project must be a git repository with a commit
   (see "The revision").

   ```sh
   npm install express @reproit/sdk
   npx reproit init --redact '$.email'
   ```

   ```text
   wrote ./reproit.toml
   wrote server.js
   wrote .gitignore
   wrote [sink] public_key in reproit.toml. The SDK seals each capture to it.
   The private key opens the captures. It is shown only now and is not saved:
   export REPROIT_PRIVATE_KEY='AGE-SECRET-KEY-PQ-1...'
   Keep it in a secret store and in the CI secret REPROIT_PRIVATE_KEY. Never commit it.
   ```

   `init` added the register import, `import * as reproit from
   "@reproit/sdk"`, and `app.use(reproit.express())` right after
   `const app = express()`. Run the `export` line in your shell, and put the
   key in your secret store. The commands that read captures need it.

2. Choose the sink. In `reproit.toml`, add the sink under the public key that
   `init` wrote. For MinIO:

   ```toml
   [sink]
   public_key = "age1pq1..."
   kind = "s3"
   url = "s3://captures/shop"
   endpoint = "http://minio:9000"
   ```

   `[sink] endpoint` wins over `AWS_ENDPOINT_URL_S3`. When the CLI on your
   laptop reaches MinIO by another address than the app, see "Configure".
   Set `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, then test the
   dependencies and the sink:

   ```sh
   npx reproit init --check
   ```

   ```text
   Dependencies in /srv/shop/package-lock.json:
     hooked        express 5.3.0
   Sink test, s3://captures/shop:
     write   ok
     read    ok
     list    ok
     delete  ok
     seal    ok
     unseal  ok
   ```

   `seal` writes a sealed test object, reads it back, and deletes it. It
   fails when `public_key` is not set or not valid. `unseal` opens that
   object with `REPROIT_PRIVATE_KEY`. When the variable is not set, the line
   is `unseal  not tested: REPROIT_PRIVATE_KEY is not set`. For an `s3`,
   `gcs`, or `azure` sink, the output then shows the bucket lifecycle rule
   that expires old captures, and the command that applies it (see
   "Retention and deletion").

3. Start the app as usual (`node server.js`). The first line is the sink
   test of the running app:

   ```text
   reproit: sink S3 http://minio:9000/captures: write, read, list, delete ok
   ```

   Send a request that fails. The failure goes to the sink at once, sealed.
   `list` opens the captures with `REPROIT_PRIVATE_KEY`:

   ```sh
   npx reproit list
   ```

   ```text
   f-1796211026461-1e693dbb8  failure  500 POST /checkout  TypeError at server.js:11: Cannot read properties of undefined (reading 'reduce')
   s-1796211026449-03850cede  success  200 POST /checkout
   2 captures
   ```

   Without the key, `list`, `check <id>`, and `keep` stop with this error:

   ```text
   error: sink: REPROIT_PRIVATE_KEY is not set. Captures in the sink are sealed: set it to the private key that `reproit init` printed
   ```

4. Replay it on your machine. No database, network, or secret is needed:

   ```sh
   npx reproit check f-1796211026461-1e693dbb8
   ```

   ```text
   FAIL still_fails        f-1796211026461-1e693dbb8  POST /checkout
          status 500: TypeError at server.js:11: Cannot read properties of undefined (reading 'reduce')
   1 checked, 1 failed
   ```

   Fix the code and check again:

   ```text
   ok   fixed              f-1796211026461-1e693dbb8  POST /checkout
          status 200
   1 checked, 0 failed
   ```

5. Keep it. `keep` masks the capture again with the `[redact]` rules of
   today, shrinks it, gives it fresh random values, scans it for secrets,
   and writes `reproit/kept/<id>.json`. Review the fields it lists, then
   commit the file with the fix:

   ```sh
   npx reproit keep f-1796211026461-1e693dbb8
   ```

   ```text
   kept f-1796211026461-1e693dbb8 (fixed) -> ./reproit/kept/f-1796211026461-1e693dbb8.json
     minimized prefix: 1 -> 0 operations
     stored fields (review before you commit):
       h1 POST "/checkout"
       h1 request header content-type = "application/json"
       h1 request $.sku = "A-1"
       h1 effect 0 database call $.params[0] = "A-1"
       h1 effect 0 database call $.sql = "SELECT price FROM items WHERE sku = $1"
       h1 effect 0 database result $.ok.rows[0].price = 0
       expected response $.total = 0
   ```

6. Run every kept check in CI. A kept check is a plain file in the
   repository, so this needs no sink, no credentials, and no private key. It
   exits non-zero when a kept check fails:

   ```yaml
   # .github/workflows/reproit.yml
   on: [push, pull_request]
   jobs:
     reproit:
       runs-on: ubuntu-latest
       steps:
         - uses: actions/checkout@v4
         - uses: actions/setup-node@v4
           with: { node-version: 22 }
         - run: npm ci
         - run: npx reproit check
   ```

   ```text
   ok   fixed              f-1796211026461-1e693dbb8  POST /checkout
          outcome is the kept fixed outcome
   1 checked, 0 failed
   ```

   Only a job that reads the sink (`list`, `check <id>`, `keep`, `triage`,
   `diff`, `want`, `prune`, `remove`) needs the key and the sink credentials. Give it
   the secret:

   ```yaml
         - run: npx reproit list
           env:
             REPROIT_PRIVATE_KEY: ${{ secrets.REPROIT_PRIVATE_KEY }}
   ```

   A lockfile made on macOS works on a Linux runner: npm installs only the
   platform package of the runner. If your registry has another address
   inside CI or a container, add `--replace-registry-host=always` to
   `npm ci --registry <url>`.

   A kept check marked `(seeded)` needs a temporary Postgres and Redis in
   CI: Docker or Podman on the runner (`ubuntu-latest` has Docker), or
   local binaries. With local binaries, set their paths on the runner, not
   in the committed `reproit.toml` (see "Fix a bug"):

   ```yaml
         - run: sudo apt-get install -y postgresql redis-server
         - run: npx reproit check
           env:
             REPROIT_SEEDED_POSTGRES_BIN: /usr/lib/postgresql/16/bin
             REPROIT_SEEDED_REDIS_SERVER: /usr/bin/redis-server
   ```

   Each check gets its own result. A check that cannot run, such as a
   seeded check with no Docker and no binaries, shows `FAIL error` with the
   cause, and the other checks still run. `check` then exits with code 2.
   It exits with code 1 when a verdict fails, and 0 when all pass.

## Node.js (Express or Fastify)

The SDK is an ES module (`"type": "module"` in your `package.json`). Import
it first in your entry file, then add the middleware right after you create
the app, before `express.json()` or any other body parser. Otherwise Repro It
records an empty request body. `reproit init` adds these lines. Recording is
the default mode once the SDK loads. `REPROIT_MODE=off` turns it off.

```ts
import "@reproit/sdk/register";
import * as reproit from "@reproit/sdk";
import Fastify from "fastify";

const app = Fastify();
await app.register(reproit.fastify);
// Express: app.use(reproit.express());
```

The SDK hooks `pg` (also Prisma through `@prisma/adapter-pg`, Drizzle, and
Knex), `redis`, `ioredis`, `fetch`, `http`, `https`, `jsonwebtoken`,
`argon2`, `bcrypt`, the clock, timers, randomness, and `process.env`. Prisma
must use the `pg` driver adapter:

```ts
import { PrismaPg } from "@prisma/adapter-pg";
const prisma = new PrismaClient({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });
```

When a hooked library changes so that the SDK cannot patch it, the app runs
unchanged. The SDK logs one warning, for example `reproit: warning: pg 9.0.0
is not hooked: it has no Client.prototype.query. Captures are incomplete.`,
and marks the captures `incomplete`.

## Rust (Axum)

Every call that leaves the process goes through a `reproit` wrapper. Run
`reproit init` in the project directory. It adds the `reproit` dependency,
`build.rs`, and `clippy.toml`, puts `reproit::init!()` first in `main`, and
adds `reproit::log::Layer` to your tracing subscriber. Then it changes each
call that the clippy ban list reports to its wrapper: the `sqlx`, `redis`,
`reqwest`, `jsonwebtoken`, and `argon2` types, `std::env::var`,
`tokio::spawn`, `axum::serve`, and the clock and randomness. The wrappers
have the same names as the raw crates, so the rest of your code stays as it
is.

`init` shows the diff and asks before it changes a file. `--dry-run` only
shows the diff, and `--yes` applies it without a question. It lists each
call that it cannot change, by file and line, and exits non-zero: edit those
yourself. After that, `cargo clippy` shows each new call that goes around a
hook. The result looks like this:

```rust
use reproit::{redis, sqlx};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    reproit::init!();
    tracing_subscriber::registry().with(reproit::log::Layer).init();
    let db = sqlx::PgPool::connect(&reproit::env::var("DATABASE_URL")?).await?;
    let cache = redis::Client::open(reproit::env::var("REDIS_URL")?.as_str())?
        .get_multiplexed_async_connection()
        .await?;
    let http = reproit::http::Client::default();
    let app = Router::new()
        .route("/items", get(list))
        .with_state(AppState { db, cache, http });
    // Adds reproit::Layer. In replay it binds no port.
    let listener = reproit::net::TcpListener::bind("0.0.0.0:8080").await?;
    reproit::serve(listener, app).await?;
    Ok(())
}

async fn list(State(state): State<AppState>) -> Result<Json<Vec<Item>>, AppError> {
    let items = sqlx::query_as::<_, Item>("SELECT id, name, stock FROM items WHERE stock > $1")
        .bind(0_i64)
        .fetch_all(&state.db)
        .await?;
    Ok(Json(items))
}
```

| Instead of | Use |
|---|---|
| `sqlx::PgPool`, `query`, `query_as`, `PgRow` | `reproit::sqlx::...` with the same names. `query_as::<_, T>` decodes rows with `serde`, and `PgRow::get` takes a column name |
| `redis::Client`, `redis::cmd` | `reproit::redis::Client`, `reproit::redis::cmd(..).arg(..).query_async::<T>(&mut conn)` |
| `reqwest::Client` | `reproit::http::Client` |
| `tokio::net::TcpListener` | `reproit::net::TcpListener` |
| `std::env::var` | `reproit::env::var` |
| `SystemTime::now`, `Instant::now`, `chrono::Utc::now` | `reproit::time::now`, `reproit::time::Instant::now`, `reproit::time::utc` |
| `tokio::time::sleep`, `interval`, `timeout` | `reproit::time::sleep`, `interval`, `timeout` |
| `rand`, `Uuid::new_v4` | `reproit::rand::u64`, `reproit::rand::fill`, `reproit::uuid::new_v4` |
| `tokio::spawn` | `reproit::spawn` |
| `jsonwebtoken`, `argon2` | `reproit::crypto::encode`, `decode`, `EncodingKey`, `DecodingKey`, `Argon2` |
| `axum::serve` | `reproit::serve` (it adds `reproit::Layer`) |

## Supported libraries

CI tests each hooked library at the oldest and newest version below, and
`reproit init --check` warns when your version is older or has a newer major
version.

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
| Node.js | `pg` | 8.0.3 | 8.23.1 |
| Node.js | `pino` | 9.0.0 | 10.4.0 |
| Node.js | `redis` | 5.0.0 | 6.4.0 |
| Node.js | `winston` | 3.10.0 | 3.19.0 |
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

## The revision

Each capture names the git commit that recorded it, so the project must be
a git repository with a commit, or the process gets `REPROIT_REVISION`.
`reproit init` adds a `build.rs` (Rust) that embeds it. A Node.js app reads
`git rev-parse HEAD`. In a container build without `.git`, pass it in:

```dockerfile
ARG REPROIT_REVISION
ENV REPROIT_REVISION=$REPROIT_REVISION
```

```sh
docker build --build-arg REPROIT_REVISION=$(git rev-parse HEAD) .
```

Without a valid revision the app runs normally, records nothing, and prints
one warning that names `REPROIT_REVISION`.

## What is captured

- A 5xx response, a thrown error, a panic, or a crash.
- An error-level log inside a request (`console.error`, pino, winston,
  `tracing::error!`), also when the app answers 200.
- An assertion. A wrong result with no error is invisible until you state
  the rule:

  ```ts
  if (item.stock < 0) reproit.fail("stock went negative");
  ```

  ```rust
  if stock < 0 { reproit::fail("stock went negative"); }
  ```

  The response does not change. The request becomes a failure capture.
  Requests that ran at the same time as the failure are in the capture too.
- A success with a new path (route, status, and the shape of its calls).
- A past request that you ask for: `reproit want <request-id>` finds it by
  its `x-request-id` header in the running instances. Each instance looks
  every 30 seconds, and `want` waits up to 2 minutes. `want` exits with 0
  when the capture is in the sink, with 1 when no instance uploaded the
  request before the wait ended, and with 2 on an error (a request ID that
  is not valid, or a sink that cannot be read).

Each error group gives at most one capture per minute. A group is the
error type, the file and function where it occurred, and the route. The
line is shown, but it is not part of the group, so an edit above the error
keeps the group. A crash group is the signal or exit code (for example
`crashed:SIGKILL`) and the route, and the function when the app saw a fatal
error. The limit applies to crashes too, also when the app restarts after
each crash: the journal directory keeps the time of each crash group.

In Rust the function comes from a backtrace, which needs line tables. The
release profile has none by default, so a Rust error then groups by its
file. To get the function, add this to `Cargo.toml`:

```toml
[profile.release]
debug = "line-tables-only"
```

## Configure

`reproit init` writes `reproit.toml`:

```toml
[app]
start = "node server.js"   # from package.json scripts.start or main

[sink]                      # where captures go. Without kind: .reproit/captures/
public_key = "age1pq1..."   # written by init. The SDK seals each capture to it
kind = "s3"                 # s3, gcs, azure, or dir
url = "s3://acme-captures/api"

[compare]
ignore = ["$.updated_at", "header:x-request-id"]   # not compared in replay

[redact]
fields = ["$.email", "$.password", "$.token", "$.phone"]   # JSON paths
headers = ["x-tenant"]      # more secret headers, besides the defaults

[record]
sample = 1.0                # the part of requests to record, 0.0 to 1.0
```

`[record] sample` is optional. The default is 1.0: every request records.
A value that is not a number from 0.0 to 1.0 turns record mode off, and
the SDK prints why. See "Cost and sampling".

`[compare] ignore` lists the parts of a response that replay does not
compare. `init` writes an empty list. An entry is a JSON path in the
response body (`$.updated_at`, `$..etag` at any depth, `$.items[*].id`, or
`$.items[0]`), or `header:<name>` for a response header in any case.
Replay removes each path from the expected body and from the replayed body
before it compares them. The rules apply to a JSON body only. Another body
is compared as a whole, and the status is always compared. Use a rule for a
value that replay cannot give back, for example a number that the app makes
from `Math.random()`, which `keep` replaces with new bytes. The rules apply
to `check`, `keep`, and `port`. A failure that fails again is compared by
its error, so the rules do not change a `still_fails` verdict.

`reproit init --redact '$.phone'` adds a rule to the defaults `$.email`,
`$.password`, and `$.token`. It does not replace them. Secret names are
redacted without a rule (see "What leaves your server").

Without `public_key`, record mode still keeps the journal, but it writes and
uploads no capture and prints `reproit: [sink] public_key is not set:
captures are not uploaded or written`. A key that is not valid turns record
mode off. Run `reproit init` again to add a key: it keeps a key that is
there and then prints no private key.

Each sink uses the standard credentials of its platform (the AWS chain, Google
Application Default Credentials, an Azure SAS token, key, or managed
identity). Credential headers, secret names, environment values, and the
`[redact]` rules are masked before anything is written to disk or sent.

MinIO or another S3-compatible store needs its endpoint:

```toml
[sink]
kind = "s3"
url = "s3://captures/myapp"
endpoint = "http://minio:9000"   # or set AWS_ENDPOINT_URL_S3 or AWS_ENDPOINT_URL
```

The endpoint comes from `[sink] endpoint`, then `AWS_ENDPOINT_URL_S3`, then
`AWS_ENDPOINT_URL`, else AWS. So `[sink] endpoint` wins over the
environment. The CLI on a laptop often reaches the sink by another address
than the app does, for example `http://127.0.0.1:9000` from the host and
`http://minio:9000` in the container network. Then do not set
`[sink] endpoint`. Set `AWS_ENDPOINT_URL_S3` in the environment of the app
to its address, and in the shell of the CLI to the address that the laptop
can reach. `reproit init --check` from the laptop tests that address.

Set `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`. The region comes from
`[sink] region`, then `AWS_REGION`, then `AWS_DEFAULT_REGION`, else
`us-east-1`. `AWS_ENDPOINT_URL_S3` is the standard AWS variable, so the AWS
SDK in your app reads it too. The engine carries the Mozilla root
certificates, so a slim image needs no CA package for an HTTPS sink.

At startup, record mode tests the sink once in the background and prints one
line, for example `reproit: sink S3 http://minio:9000/captures: write, read,
list, delete ok`. A sink error names the host, the bucket, the operation,
and the status, with a hint:

```text
S3 LIST https://s3.us-east-1.amazonaws.com/captures/myapp/captures/: 403 InvalidAccessKeyId. For MinIO or another S3-compatible store, set [sink] endpoint.
```

Later sink failures do not stop the app either. When uploads start to fail,
the SDK prints one warning with the same error,
`reproit: uploads to the sink fail, captures wait in the spool: <error>`.
The captures then wait in the spool. When the spool cannot be written (the
disk is full), the warning says
`the spool cannot take captures: captures are dropped` instead. When the
sink works again and the spool is empty, it prints
`reproit: uploads to the sink work again, N spooled captures sent`. The app
and `reproit run` share the spool. Only the app sends the spooled captures,
so one outage gives one warning. When several app processes share the
spool, the process that sent the spooled captures prints the number, and a
process that sent none prints the line without it. When the spool is full,
it prints one warning and drops the oldest captures.

To keep crashes that kill the process, start the app with the supervisor.
It reports the crash at once, with the signal or exit code and the memory
use. Without it, the app reports the crash at its next start, as
`crashed:unknown` (see "What leaves your server"). Each crash gives at most
one capture per crash group per minute. The limit holds across restarts
when the journal directory stays, for example with `restart: on-failure`.
npm does not put `reproit` on `PATH`, so add `node_modules/.bin` to it.
The app user must be able to write the journal directory. When the app does
not run as root, make the directory and give it to the app user:

```dockerfile
WORKDIR /app
ENV PATH=/app/node_modules/.bin:$PATH
ENV REPROIT_JOURNAL_DIR=/var/reproit
RUN mkdir -p /var/reproit && chown node:node /var/reproit
USER node
CMD ["reproit", "run", "--", "node", "server.js"]
```

Mount a volume at `/var/reproit` to keep the journal and the crash limit
across restarts. A new named volume takes the owner of the directory in the
image. A directory that the app cannot write gives one warning, and the app
runs with no journal and no crash capture.

Do not use `npx` in `CMD`. It does not pass `SIGTERM` on, so the uploads
cannot drain when the container stops.

Each crash that the supervisor sees gives one line, also when it gives no
capture, for example:

```text
reproit run: the app ended with SIGKILL: 1 crash capture, 15 held back by the crash limit (one capture per crash group per minute)
reproit run: the app ended with SIGKILL: no operation was in flight, so there is no crash capture
```

When a process ended with no supervisor, or the whole container was killed,
the next start prints the same summary once, for example `reproit: an
earlier process ended without a clean exit: 1 crash capture`.

The supervisor exits with the exit code of the app, or with 128 + N when
signal N ends the app. When the supervisor itself is killed, for example by
`SIGKILL`, the app ends too (on Linux), and the container exits with 137, so
`restart: on-failure` starts it again. The requests that ran at that time give
a `crashed:unknown` capture at the next start, one for each crash group.

## Cost and sampling

Record mode records each call of each request, and redacts it before it
writes the journal. This costs CPU. At saturation (`examples/bench.sh`,
32 concurrent requests, on an Apple M1 Ultra):

| App | Off | `sample = 1.0` | `sample = 0.1` | `sample = 0.0` |
|---|---|---|---|---|
| todo-express, requests/s | 5,689 | 3,602 (-37%) | 5,184 (-9%) | 5,209 (-8%) |
| todo-express, CPU per request | 303 us | 501 us | 366 us | 331 us |
| todo-axum, requests/s | 3,229 | 3,068 (-5%) | 3,145 (-3%) | 3,185 (-1%) |
| todo-axum, CPU per request | 351 us | 538 us | 396 us | 366 us |

The Axum app does not use all its CPU at this load, so its throughput
changes less than its CPU. On a host that is busy, the CPU per request
shows the cost. We recommend `sample = 0.1` for a service that is busy.

The cost grows with the number of dependency calls (database, cache, HTTP,
crypto) in a request, and with what the calls hold. A call whose data
holds personal data, a card number, or a name under a `[redact] fields`
rule costs more, because redaction must parse it before the journal write.

**Node.js, a realistic service.** A Fastify 5 app with `pg`, `ioredis`,
and outbound `fetch`, in the shape of an adoption trial, with
`[redact] fields = ["$.email", "$.password", "$.token", "$.name"]`:

- `GET /users/:id` makes 1 call: a cache read that returns a user as JSON
  text, with a name and an email.
- `POST /orders` makes 5 calls: 2 SQL reads, 1 `fetch` POST with a card
  number in its body, 1 SQL insert, and 1 cache delete.

The container had 2 CPUs. The CPU is the cgroup total of the container,
so it includes `reproit run` (the supervisor). The supervisor used less
than 1 us per request. The load was 16 concurrent requests, closed loop,
20,000 requests after 2,000 for warm-up, in 5 rounds that interleave the
modes. The host was an NVIDIA DGX Spark (ARM64), with a load average of 2
to 5 during the runs. Each value is the median of the 5 rounds, and the
range of the rounds is in brackets.

| Route | Node.js | Off | `sample = 1.0` | `sample = 0.1` |
|---|---|---|---|---|
| Half `GET /users/:id`, half `POST /orders` | 22 | 224 us | 430 us [417-442] (+206) | 310 us [300-320] (+86) |
| Half `GET /users/:id`, half `POST /orders` | 24 | 205 us | 378 us [368-388] (+173) | 260 us [257-298] (+55) |
| `GET /users/:id` only (1 call) | 22 | 50 us | 93 us [90-97] (+43) | 67 us [64-68] (+17) |
| `GET /users/:id` only (1 call) | 24 | 51 us | 94 us [90-97] (+43) | 63 us [61-67] (+12) |
| `POST /orders` only (5 calls) | 22 | 356 us | 697 us [685-699] (+341) | 508 us [481-542] (+152) |
| `POST /orders` only (5 calls) | 24 | 324 us | 589 us [567-604] (+265) | 401 us [381-425] (+77) |

At `sample = 1.0` the mixed load lost 47% of its throughput on Node.js 22
(6,033 to 3,180 requests/s) and 45% on Node.js 24 (6,775 to 3,757). At
`sample = 0.1` it lost 24% and 18%.

So at `sample = 1.0`, plan for about 45 us for a request with 1 call, and
about 55 to 75 us for each call after that. A call with a body or
personal data is near the top of that range. At `sample = 0.1` most of
the cost is the request context, which is not related to the sample:
Node.js 22 propagates it with an async hook on each promise, and a route
that makes many promises pays more. Node.js 24 and later cost less. Use
Node.js 24 or later for a busy service.

**Rust.** `BENCH_ROUTE=/health` (no calls) and `BENCH_ROUTE=/todos`
(3 calls) loaded one route of todo-axum each, at 8 concurrent requests on
an Apple M1 Ultra. The cost of a call is the difference between the two
routes, divided by 3:

| Mode | CPU per request, with no calls | CPU per dependency call |
|---|---|---|
| `sample = 1.0` | 40 us | 65 to 76 us |
| `sample = 0.1` | 12 us | about 6 us |
| `sample = 0.0` | 2 us | about 7 us |

Use these figures with your own count of calls per request. Measure your
own app the same way: CPU per request is steadier than latency. Measure
the whole container (`cpu.stat` of its cgroup), not only the app process.

To lower the cost, record only a part of the requests:

```toml
[record]
sample = 0.1
```

The SDK decides once, when a request starts. A request that is not sampled
runs its hooks as in off mode. It writes only its ID and method to the
journal, with no data. These rules do not change:

- A failure is always captured. When a request that is not sampled fails,
  crashes, or logs an error, you get a capture of it. The capture has the
  request line, the status, and the error, but no calls, so it is marked
  `incomplete` and `reproit check` cannot replay it.
- The failure also makes its route record every request in full, for 10
  minutes or until a failure on that route is captured in full. The next
  failure there is a full capture that replays. At most 64 routes do this
  at the same time.
- Startup, jobs, and scheduled tasks always record. The sample applies only
  to inbound HTTP requests and the tasks they start.

Sampling has limits. The requests before a failure in its capture are only
sampled ones. `reproit want` finds only sampled requests. A failure that
occurs only once gives an incomplete capture.

## What leaves your server

**Stored on the server's disk** (`REPROIT_JOURNAL_DIR`, default
`.reproit/journal/` in the working directory):

- The journal: one file per process, 256 MiB by default (`[capture]
  journal_mib`, 64 to 16,384), or an eighth of the container memory limit
  when that is smaller. It holds the requests that run now and a ring of the
  most recent finished ones, so a crash or a `reproit want` can still find
  them. Old requests are overwritten. The file is allocated when it is made.
  After a clean exit with no crash, it is deleted.
- Each journal record is redacted, then encrypted (AES-256-GCM). The key is
  made by `reproit run` when it starts, given only to the app in
  `REPROIT_JOURNAL_KEY`, and never written to disk. So a copy of the file, a
  backup, or a volume snapshot shows only the file header (the revision, the
  runtime and SDK version, the process ID, the start time, and the memory
  limit), and for each record its kind, the operation ID (`h12`, `h12/t3`, a
  digest for an ID from a queue message), and the masks of its subjects.
  The supervisor reads the journal after a crash, and the app reads its own
  journal for `reproit want`. Without the supervisor, each process makes its
  own key.
- The header also holds the record key, sealed to `[sink] public_key`. When
  the journal key is gone (no supervisor, or the container was killed with
  the supervisor), the next start uploads the sealed records of the
  first unfinished request, with the sealed record key, as one sealed crash
  object. Its route is sealed too, so all such crashes are one crash group:
  at most one sealed crash object per minute.
  Only `REPROIT_PRIVATE_KEY` opens it: `reproit list`, `check`, and the other
  commands make the crash capture from it. Without `public_key`, the next
  start prints one line, reports no crash, and deletes the journal.
- The spool (`spool/` in the same directory, so `.reproit/journal/spool/` by
  default): at most 64 MiB of sealed captures that could not be uploaded
  yet. The SDK uploads them later and then deletes them. When it is full,
  the oldest capture is deleted.

Both hold only redacted data (see **Redaction** for what it masks and what it
does not), both are encrypted, and only the app user can read them (mode
`0600`, or an owner-only ACL on Windows). When the disk is full, the SDK
writes neither, prints one warning, and the app runs on. It writes them again
when space returns, and prints one line. Captures still go to the sink in
this time, but a capture that fails to upload is dropped.

**Uploaded**, only to the sink in `reproit.toml` (your bucket or directory,
never to Repro It):

- A capture of each failure (at most one per error group per minute), each
  crash (also at most one per group per minute), each success
  with a new path, and each request you ask for with `reproit
  want`. Nothing else leaves the server.
- A capture holds the request (method, path, headers, and the body up to 256
  KiB), the response, each dependency call with its result (SQL with its
  parameters and rows, Redis commands and replies, outbound HTTP requests and
  responses), the clock and random values, the environment variables the app
  read, crypto results, the error, and the requests that ran before it in the
  same process (at most 64, 4 MiB).
- At startup, record mode also writes, reads, lists, and deletes one test
  object under `check/` in the sink.

**Sealed captures:** the SDK encrypts each capture before it writes or
uploads it: to every sink kind, to `.reproit/captures/`, and to the spool.
It seals to `[sink] public_key` with age (`age-encryption.org/v1`) and its
hybrid post-quantum recipient (ML-KEM-768 and X25519). The public key starts
with `age1pq1`, and the private key with `AGE-SECRET-KEY-PQ-1`. A capture
holds the clock and random values that replay needs, so a person with read
access to the bucket could make valid tokens from a plain capture. With the
seal, only a holder of the private key can read it. The CLI opens captures
with `REPROIT_PRIVATE_KEY`. A capture is a standard age file, so `age -d -i
key.txt` (age 1.3 or later) also opens it.

Without the private key, a person with read access to the sink can see only:

- The object names `captures/<id>.json` and `triaged/<id>.json`. The ID
  holds the label (`f` for a failure, `s` for a success) and the capture
  time in milliseconds.
- The triage items `triage/<error identity>.json`, with their state and
  assignee.
- The requests of `reproit want` under `wanted/`, and the test objects
  under `check/`.
- The empty index objects `subjects/<mask>/<id>.json`. Their names are masks
  of person identifiers. A spool file on the server also starts with the
  object name and these masks, so that the upload can write the index.
- The size and the time of each object.

Kept checks in `reproit/kept/` are plain JSON, because you review them
before you commit them.

**Redaction** runs in the engine before anything is written to disk or sent.
It replaces these values everywhere in the capture:

- The values of credential headers (`authorization`, `cookie`, `set-cookie`,
  `proxy-authorization`, `x-api-key`, `x-auth-token`, `x-csrf-token`,
  `x-amz-security-token`) and of the names in `[redact] headers`.
- Each value under a secret name, with no rule: a JSON key in a body,
  database row, cache value, or dependency result, a request or response
  header (inbound and outbound), and a query parameter (inbound path and
  outbound URL). A name is secret when it contains `password`, `passwd`,
  `secret`, `token`, `api_key`, `access_key`, `private_key`, `credential`,
  `session_id`, `signature`, `cvv`, `cvc`, or `card_number`, in any case and with or without
  `-`, `_`, or `.` (`x-access-token`, `accessToken`, `password_hash`), or
  when it is `session` or `sid` (the session claim of a JWT). A name that
  ends in `type` (`token_type`) is not secret. A value that a random call of
  the same capture made (a session UUID) stays raw, because replay needs it,
  and `keep` and `port` give it a fresh value or a mask. Under a JSON key, only strings are masked: numbers and booleans
  stay (`max_tokens`).
- The `[redact] fields`: the JSON path in request and response bodies, and
  its last name at any depth in dependency results (database rows, cache
  values, outbound HTTP bodies, and crypto results such as JWT claims) and as
  a query parameter.
- A positional SQL parameter (`$1`) whose column has a secret name or the
  last name of a `[redact] fields` path. The column comes from the SQL text
  in `INSERT INTO t (a, b) VALUES ($1, $2)` and in `a = $1` (in `SET` and
  `WHERE`). Other SQL forms give parameters no name.
- The token that a JWT sign call returns, and the password hash that a
  bcrypt or argon2 hash call returns.
- Personal data with a known shape, in any text and with no rule: an email,
  a phone number in E.164 form (`+1 212 555 0199`) or a North American form
  (`(212) 555-0199`, `212-555-0199`, `212.555.0199`), a US Social
  Security number (`078-05-1120`), and a payment card number. This includes
  free text such as a gift message, SQL text, error messages, and
  URL-encoded values in a path, a URL, or a form body (`carol%40corp.io`,
  `%2B1+212+555+0199`). Digit runs that are not cards, dates, times,
  UUIDs, prices, versions, IP addresses, and file names such as
  `icon@2x.png` are not masked.
- A payment card number is a number of 13 to 19 digits that passes the
  Luhn check. The brand is not checked. The digits can have separators
  between them: one space, `-`, `.`, `/`, or a run of 2 or 3 spaces. A
  number uses one kind of separator, or none. With one space or `-`, the
  groups of digits are free. With `.`, `/`, or 2 or 3 spaces, the groups
  must have the shape of a card: groups of 4 with a last group of 1 to 4
  digits (`4111.1111.1111.1111`, `4111/1111/1111/1111`,
  `4111  1111  1111  1111`), or 4-6-5 and 4-6-4 (`3782/822463/10005`). So
  a date (`2024/01/15`), a version (`1.2.3.4`), or an IP address is not
  masked. A run is all the digits that follow each other with a separator
  between two digits. When a run is not a card as a whole, each part of it
  that is whole groups with one kind of separator, or one group alone, is
  tested with the same rules. Each part that passes is masked, and the
  other bytes stay: in `4111 1111 1111 1111 12/25` and
  `/cards/4111111111111111/2`, the date and the path stay. Parts with the
  groups of a card are taken first, then the others, from left to right
  with no overlap. A date or a version in a long run stays in clear. A
  number that mixes separators, such as `4111 1111-1111.1111`, is not a
  card. A run of 12 digits, or one group of 20 digits, is not a card. A
  part that touches a letter or `_`, such as a run in a hex digest, is part
  of a word and is not a card. A `-` before the number and a separator
  after it are not part of it.
- A card can also be a JSON number: `{"pan": 4111111111111111}` becomes the
  mask, as a string. A negative number is not a card. An integer is read
  exactly. A number with a fraction or an exponent (`4111111111111111.0`)
  is a card when its value is a whole number of 13 to 19 digits that pass
  the Luhn check.
- About 1 in 10 runs of 13 to 19 digits passes the Luhn check by chance.
  So redaction also masks some values that are not cards, such as a
  timestamp in milliseconds or microseconds or a 19-digit ID in a body or a
  database row. This is intentional: a masked ID only changes the capture,
  but a card in clear is a PCI DSS breach. Replay is not affected: a live
  number at the place of a mask is read as its digits, so `Date.now()` that
  replay gives again matches its mask, as a number or as text. Times and
  IDs that Repro It writes itself (the capture time, operation times, call
  keys) and clock and random results are never read. JavaScript holds a
  number above 2^53 with changed last digits, so a Node.js app that keeps a 17 to 19 digit card as a number
  writes other digits, which can stay in clear. Keep card numbers as
  strings. `reproit keep` and `reproit port` refuse a check that still
  holds a card number in any of these forms.
- A `[redact] fields` rule never masks the column names in a database
  result. So a rule for `$.name` masks the value of a `name` column, but
  not the word `name` as a key in a cached JSON value.
- JSON stored as text: a cache value or argument, a string in a database
  row or parameter, a body sent as text, and a string inside a JSON body.
  Each field rule applies there by its last name at any depth, and each
  secret name masks the strings under it. Only the bytes of the value
  change, so a row that the app cached with `JSON.stringify` or serde_json
  holds the same mask as the row itself, and replay matches. Text over
  256 KiB or 64 levels deep, or text that starts as JSON but is not valid,
  is masked whole when it holds the quoted key of a rule.

Values with no shape and no rule stay in clear: a name, a street address,
or the last four digits of a card (`card_last4`). PCI DSS allows the last
four digits in clear, and a value of four characters would be replaced in
unrelated text everywhere in the capture. Add a `[redact] fields` rule for
each field of this kind, for example `$.name` or `$.address`.

A field rule changes what replay gives the app: the app gets the mask, not
the value. When the app computes other values from a masked field, such as
initials from a name, replay of a success can give a false result:

- `changed`, when only the computed value differs. For example
  `$.initials: "BL" became "R"`, because a mask has no space.
- `diverged`, when the code takes another path on the mask, for example
  when it fails on a name with one word where production did not.

A failure that does not depend on the masked value still replays as
`still_fails` and `fixed`. For a success check of such a route, do one of
these:

- Add the path of the computed value to `[compare] ignore`, so `changed`
  does not count it:

  ```toml
  [compare]
  ignore = ["$.initials"]   # JSON paths, or header:<name>
  ```

- Do not keep a success check that gives `diverged` on the mask. Keep a
  failure check, or an assertion, for that route.

A capture recorded before the rule holds the value in clear and replays as
`same`.

It replaces the value of each environment
variable the app reads, also inside dependency calls and results, except
`NODE_ENV`, `TZ`, `RUST_LOG`, and the names in `[redact] keep_env`. It
replaces the password in a connection URL. A mask is a keyed
digest, for example `redacted-3f2a...` or `redacted-...@redacted.invalid`, so
equal values still match in replay, and a mask cannot be reversed by
guessing. The key is `REPROIT_REDACT_KEY`, a random secret of 32 or more
bytes that you set in the app's environment (`openssl rand -hex 32`) and keep
in your secret store, never in the sink or the repository. With it, masks are
the same in every process, and an email is trimmed and lowercased before it is
masked. Without it, or with a shorter value, each process uses a new random
key and prints one warning, and captures get no subject index (see "Deletion
by person"). `check` reads the same variable: when a capture's masks come from
the same key, a masked response value is compared exactly. Otherwise a mask
matches any string, and any number that redaction masks (a card number by
the Luhn rule). The mask of a bcrypt or argon2 hash is a hash string of
the same kind whose salt starts with `redacted`, so the app can still parse it
in replay. In replay, a recorded mask in a database parameter, a cache
argument, or a JSON body of an outbound request matches any string, and any
number that redaction masks, because the app can make that value itself (a
reset code from recorded randomness, or a time from the recorded clock).
Every other value of the call must stay the same. A recorded mask inside
JSON text (a cache argument or a database parameter) matches any value at
its place, for the same reason.
Error messages lose your home directory and known secrets.

`reproit keep` refuses to commit a check that still holds an email, a token,
or a key, or an unmasked value under a secret name (a JSON key, a header, or
a query parameter). An email at an example domain (`example.com`,
`example.net`, `example.org`, and names that end in `.example`, `.test`,
`.invalid`, or `.localhost`) is test data, and `keep` allows it.

When `keep` stores a new expected outcome (a `fixed` failure or a `changed`
success), it masks that outcome as record masks a capture first. So a time
from the recorded clock that passes the Luhn check is stored as a mask, not
refused. With the same `REPROIT_REDACT_KEY` as the capture, the masks are
the masks of record, and `check` compares them exactly. Without that key
(for example in CI with no key), a new mask comes from a key of that
process only. The kept check then names no key, and each of its masks
matches any string or card number, as without the key.

A capture stores each random value that the app drew, because replay needs
it. A token that the app makes from these values can be made again from the
capture. So `keep` and `port` replace each random value with new bytes of
the same length, also where its hex or UUID form appears in the capture,
and replay again. When the verdict changes, they refuse and name each
random value that the verdict needs, for example
`GET /work effect 5: random 8 bytes from Math.random: same -> changed`. A
random value inside a digest, such as a session ID in signed JWT claims,
cannot be replaced, so they refuse such a check.

**Retention and deletion:**

- A capture in the sink expires after 30 days (`[sink] retention_days`, at
  most 365). When `[sink] kind` is `s3`, `gcs`, or `azure`, `reproit init`
  and `reproit init --check` print the bucket lifecycle rules. `init` writes
  no `kind`, so run `reproit init --check` after you set the sink. `reproit
  prune` deletes expired captures from any sink.
- While a triage group is open, its failures do not expire with the
  retention days. They move from `captures/` to `triaged/` in the sink. When
  you set the group to `fixed` or `ignored` with `reproit triage <identity>
  --state ignored`, they move back to `captures/` and expire like the others.
- A triage group is an error group (see "What is captured"). Captures made
  before groups used the function have no function, so they form their own
  group by file. A triage item that was set under an older identity (with
  the line) still applies to the captures with that line, until you set the
  item of the new group.
- No capture stays longer than 365 days, also in an open group. `reproit
  prune` counts from the time of the capture. The bucket rules count from the
  last move between `captures/` and `triaged/`, so without `prune` a capture
  can stay up to 365 days after it was triaged.
- `reproit remove <id>` deletes one capture now.
  `reproit remove <id> --reason <text>` deletes a kept check.
- Kept checks are files in your repository (`reproit/kept/`), deleted like
  any file. Git history still holds a deleted file.

**Deletion by person:** one person's data can be in many captures, also in
the earlier requests that another user's capture carries. With
`REPROIT_REDACT_KEY` set, the SDK writes an index when it uploads a capture:
one empty object `subjects/<mask>/<capture id>.json` for each value that a
`[redact] fields` rule masked, and for each email, phone number, SSN, and
card number that redaction found by its shape, from the target
request and every earlier request in the capture. Values under a secret
name, such as a token, are not indexed. A capture with more than 4,096 such
values is not uploaded.

```sh
REPROIT_REDACT_KEY=... reproit remove --subject alice@corp.io --dry-run
REPROIT_REDACT_KEY=... reproit remove --subject alice@corp.io
```

A phone number, an SSN, or a card number finds its captures in any of the
forms above. It
masks the value with the key, reads the index, and deletes each listed
capture in `captures/` and `triaged/` (also in an open triage group), each
kept check that holds the mask, and the index. It prints each one and the
count. It stops before it deletes anything when more than 100,000 captures
hold the value. A capture recorded without the key, or with another key, has
no index entry for the value: delete it by ID or let it expire. A crash
capture that the supervisor makes, or a `want` capture, has no index entry
for a phone number or an SSN that redaction found by its shape, because the
journal holds only its mask. A crash reported at the next start has one: the
journal keeps the subject masks of each record in clear.

## Fix a bug

```sh
export REPROIT_PRIVATE_KEY='AGE-SECRET-KEY-PQ-1...'   # from reproit init: opens the captures
reproit list                  # captures in the sink (npx reproit with Node.js)
reproit diff <id>             # what separates this failure from a success
reproit check <id>            # replay with your current code
# ... fix the code ...
reproit check <id>            # fixed
reproit keep <id>             # commit reproit/kept/<id>.json
reproit check                 # in CI: every kept check
```

Replay serves the recorded calls. When your fix changes a database or cache
call (an atomic update for a race, a cache invalidation), `check` and `keep`
run seeded replay: a temporary Postgres and Redis with the rows the capture
read, in Docker or Podman. The result is marked `(seeded)`. Requests that ran
at the same time run at the same time again, in their recorded order, 20
times.

Seeded replay needs the app's tables. An app that creates them at startup
needs nothing more. Any other app names its migration command, which runs
with `DATABASE_URL` set to the temporary database:

```toml
[seeded]
migrate = "npx prisma migrate deploy"
```

Without Docker, also name local binaries:

```toml
[seeded]
postgres = "/usr/lib/postgresql/17/bin"   # initdb, postgres, pg_ctl, psql
redis = "/usr/bin/redis-server"
```

These paths differ from machine to machine. To set them on one machine
(a CI runner) without a change to the committed `reproit.toml`, set
`REPROIT_SEEDED_POSTGRES_BIN` (the directory) and
`REPROIT_SEEDED_REDIS_SERVER` (the program). A variable takes the place of
the value in the file. Each must be an absolute path to a directory or a
file that exists, else the seeded check gives an error that names the
variable. `redis-cli` must be in the directory of `redis-server`. When a
variable is set, seeded replay uses the local binaries, also when Docker
runs. The paths in `reproit.toml` apply only when Docker and Podman do not
run.

Seeded replay proves a read only when it knows every row that the read can
find. So each read of a table must do one of these:

- Filter by a unique key (the primary key or another unique column) with
  `column = $n`, for example `WHERE sku = $1` or `WHERE email = $1`.
- Read the whole table, with no filter and no limit that leaves out rows.

A read can also find no row that the capture never read in these cases,
so it needs none of the above:

- It is a `SELECT` that the capture holds, at the same place in the same
  request, and it gives the recorded result again. This is the usual case
  for the earlier requests of a long-running process that a capture holds
  before the failing request.
- It filters with `column = $n` and the parameter is null. `= NULL` is never
  true, so it finds no row (`/users/not-a-number` that parses to null).
- Its parameter cannot be a value of the column: text with no digit for an
  integer column, or text that is not a UUID for a `uuid` column. Postgres
  refuses the parameter before it reads a row.
- It filters by the full unique key that an earlier read of the capture
  found no row for, with only that key in its `WHERE`, before any write of
  the captured requests.

Seeded replay also needs the primary key of each row that a read returns.
The read can select the key, or bind it with `column = $n`. A read by
another unique key that does not select the primary key works only when
another read of the capture returned the same row with its primary key.
A key inside `OR` or `NOT`, a join, a subquery, a function on the column,
and a cast on the parameter (`sku = $1::text`) do not bind the key. When a
recorded read does not meet these needs, `check` gives `incomplete` and says
what to change in the query. The message names the request that made the
read, for example `in the prefix operation h3 (GET /users/:id), before the
target`. Change the query, then capture the failure again.

When the temporary database or cache fails during a run (a container
stops, a connection resets, or the CLI cannot reach the containers),
`check` stops with an error that names the cause and gives no verdict. A
CLI that runs in a container and uses the host's Docker socket cannot reach
the sockets of the containers that it starts. Run the CLI on the host, or
set `REPROIT_SEEDED_POSTGRES_BIN` and `REPROIT_SEEDED_REDIS_SERVER` to
local binaries in the CLI container.

A wrong result with no error: add an assertion, then send the requests
again. A capture from before the assertion is a success, so Repro It needs a
new capture, which is a failure. Check that this capture gives
`still_fails` with `reproit check --seeded <id>`, fix the code, and check
that it gives `fixed`. The first check must be seeded: a plain check before
the fix replays the recorded answers, so it fails even when seeded replay
cannot bring the bug back. If it gives `diverged` because seeded replay
could not keep the recorded order, the race had more concurrent requests
than the app's connection pool: capture it again with fewer. The first
check matters: seeded replay starts from the first value of each row the
capture read, so a change from outside the app during the captured requests
(a manual update, another service) makes the seeded state wrong, and then
the old capture does not fail.

`diverged` means the replay met a call with no recording, so it proves
nothing. `incomplete` means seeded replay can read state that the capture
never read, so it proves nothing either. `check` always fails on both,
whatever `[check] block` says. The
message names the call and, when it is not the replayed request, its
operation: `env PAYMENTS_URL` for an environment variable that the capture
did not read, `http POST http://payments/charges` for a new request, or
`h0 (POST /signup): clock wall`.

When your fix makes a new http call or reads a new environment variable,
the output also gives the call kind, target, and `call_key`, and the
command that fills it in. Write the response to a file, then run the
command:

```sh
reproit port <id> --answer <call_key> paid.json
```

```json
{"ok": {"status": 200, "headers": [], "body": {"encoding": "json", "value": {"paid": true}}}}
```

An env answer is `{"ok": {"value": "<text>"}}`. A failed call is
`{"error": "<message>"}`. `port` checks the answer against the call kind
and refuses a wrong one. It refuses a `call_key` that the capture already
recorded, because an answer never replaces a recorded call. When replay then
stops at the next new call, run the printed command, which keeps the earlier
answers. The kept check marks each answer, and every verdict lists them,
for example `fixed (1 answered call: POST payments/charge)`, so a reviewer
sees what the fix assumes.

When your fix reads table rows that the capture never read, seeded replay
gives `incomplete` and names that read with its `call_key`. The answer is
the rows that the read finds, by column name. The output lists the columns
and the primary key of the table:

```json
{"ok": {"rows": [{"code": "EU", "shipping_cents": 500}]}}
```

`port` checks each row against the columns of the table. Each row must hold
the primary key, and some row must have the key that the query asks for.
The rows become seed rows of the temporary database. `port` refuses a row
with the key of a row that the capture read or made, because an answer never
hides a recorded row. The verdict lists the read, for example
`fixed (1 answered call: database SELECT shipping_cents FROM regions WHERE
code = $1)`. A write takes no answer, because seeded replay runs it against
the seeded rows. A cache read takes no answer, because seeded replay gives a
key that the capture never read no value, as an empty cache does.

`port` writes the check to `reproit/kept/` through the same steps as
`keep`. A `fixed` failure or a `changed` success stores the new outcome as
expected, masked as record masks it. Each random value gets new bytes (see
"What leaves your server"). The same scan refuses a card number, a token, a
key, or an unmasked value under a secret name. The output lists the stored
fields of the check. `port` refuses a verdict that `keep` refuses, such as
`different_failure`. `port` does not shrink the check, because its list of
changes points into the check as ported. Run `reproit keep <id>` on the
ported check to shrink it.

Before `keep` and `port` write a check, they mask all of it again with the
`[redact]` rules of `reproit.toml`: the answers, the `--set` values, the
new expected outcome, and values that were recorded before a rule named
them. When this masks a new value, they replay once more, and they refuse
the check when the verdict changes. Add a rule, such as `$.name`, and port
or keep again to remove a name from a check. The list of changes of a port
holds a mask in place of each old value, so it shows where a value
changed, not what it was. The new value is the value that the check stores
at that place.

The list of stored fields shows each value that the check stores, with its
place: request headers and bodies, SQL parameters and rows, outbound
requests and their responses, cache arguments, answers, and responses. It
shows each value whole, in quotes, with control characters escaped, and
every item of an array. A mask shows as `(redacted)`. The list does not
show the call keys, times, and body digests of the recorder, or clock and
random results. A name or an address has no shape that a scan can find, so review
the list before you commit.

`reproit --help` and `reproit <command> --help` list every option. Agents can
use the same operations through `reproit mcp`. The design and its decisions
are in [docs/design.md](docs/design.md).

## Develop

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd sdk-ts && npm ci && npm run build:native && npm run typecheck && npm run lint && npm test)
examples/acceptance.sh todo-axum      # the reference scenario, needs Docker
examples/seeded.sh todo-express       # seeded replay of a race and a stale cache
sdk-ts/scripts/prebuild.sh            # the prebuilt binaries for every platform
examples/init-test.sh                 # reproit init converts the plain todo-axum app
examples/registry/registry.sh start local   # a local npm registry, then: publish <url>
node scripts/compat.mjs run node pg 8.0.3    # one entry of the tested-versions matrix
```
