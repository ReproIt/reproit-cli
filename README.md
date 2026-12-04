# Repro It

Repro It records the failures of a web server in production and replays them
on your machine or in CI, so you can fix a bug and prove the fix with the
real request.

The SDK in your server records each request with every input from outside the
process: database rows, cache replies, HTTP responses, the clock, randomness,
and secret crypto results. A failure becomes a redacted, encrypted capture in
your own bucket. `reproit fix` replays it against your current code with no
network, database, or secrets, and tells you `still_fails` or `fixed`.

You learn six commands: `init`, `bugs`, `fix`, `keep`, `check`, and `remove`.

## Install

```sh
npm install @reproit/sdk          # Node.js 22.18 or later: Express, Fastify
cargo install --git https://github.com/ReproIt/reproit-cli reproit-cli   # Rust: Axum
```

npm installs the engine and the `npx reproit` command for your platform
only (Linux, macOS, Windows), with no Rust toolchain. Until the first release
is on npm, add `--registry <url>` with your team's registry. The Rust crate
is not on crates.io yet.

## First capture

1. **Set up.** The project must be a git repository with a commit. `init`
   asks where captures go, or takes it with `--sink`.
   `reproit init --sink s3://captures/shop --redact '$.phone'` writes
   `reproit.toml`, adds the SDK to your code, makes the keys, tests the
   sink, and on `s3` and `gcs` sets the bucket rule that deletes captures
   after 30 days. It prints two keys one time only:

   ```text
   export REPROIT_PRIVATE_KEY='AGE-SECRET-KEY-PQ-1...'
   Set this one secret in the server's environment, and keep it in your secret store: `reproit remove --subject` needs it.
   REPROIT_REDACT_KEY=3f2a...
   ```

   Keep `REPROIT_PRIVATE_KEY` in your secret store and in CI: it opens the
   captures. Set `REPROIT_REDACT_KEY` on the server. Never commit either one.
   `init` exits with 1 when a dependency does I/O that no hook records, or the
   sink fails. `reproit init --check` runs only these checks, for CI.

2. **Find the bug.** Deploy as usual, with no wrapper. The first log line of
   the app is the sink test. Send a request that fails: the failure goes to
   the sink at once. `reproit bugs` lists the failure groups, newest first:

   ```text
   9c1d2e3f4a5b6c7d   3x POST /checkout TypeError at server.js:11: Cannot read properties of undefined (reading 'reduce')
   1 bugs. Run `reproit fix <identity>` to see what separates them.
   ```

3. **Fix it.** `reproit bugs --captures` lists each capture with its ID.
   `reproit fix <id>` replays one capture with your current code and prints
   the verdict and the fields that separate the failures of the route from
   its successes (every failure got `discount: null`, every success a
   number). Edit the code and run it again until it says `fixed (recorded)`.

4. **Keep it.** `reproit keep <id>` masks the capture again with today's
   rules, shrinks it, gives it fresh random values, scans it for secrets, and
   writes `reproit/kept/<id>.json`. Review the fields it lists, then commit
   the file with the fix.

5. **Check in CI.** A kept check is a plain file, so CI needs no sink, no
   credentials, and no key. `check` exits with 1 when a verdict fails and
   with 2 when a check cannot run:

   ```yaml
   - run: npm ci
   - run: npx reproit check
   ```

## Add the SDK

`reproit init` makes these edits. It shows the diff and asks before it
changes a file: `--dry-run` only shows it, and `--yes` applies it.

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

**Rust.** Every call that leaves the process goes through a `reproit`
wrapper with the same name as the raw crate. `init` adds the dependency,
`build.rs`, `clippy.toml`, and `reproit::init!()`, and changes each call that
the clippy ban list reports. Then `cargo clippy` reports each new bypass.

| Instead of | Use |
|---|---|
| `sqlx::PgPool`, `query`, `query_as`, `PgRow` | `reproit::sqlx::...` with the same names |
| `redis::Client`, `redis::cmd` | `reproit::redis::Client`, `reproit::redis::cmd` |
| `reqwest::Client`, `std::env::var` | `reproit::http::Client`, `reproit::env::var` |
| `SystemTime::now`, `Instant::now`, `chrono::Utc::now` | `reproit::time::now`, `reproit::time::Instant::now`, `reproit::time::utc` |
| `tokio::time::sleep`, `interval`, `timeout` | `reproit::time::sleep`, `interval`, `timeout` |
| `rand`, `Uuid::new_v4`, `tokio::spawn` | `reproit::rand::fill`, `reproit::uuid::new_v4`, `reproit::spawn` |
| `jsonwebtoken`, `argon2` | `reproit::crypto::encode`, `decode`, `EncodingKey`, `DecodingKey`, `Argon2` |
| `axum::serve` | `reproit::serve` (it adds `reproit::Layer`) |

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

## Deploy

The SDK needs no wrapper and no sidecar. It needs a writable directory for
its journal (`REPROIT_JOURNAL_DIR`, default `.reproit/journal/`):

- **Crashes.** When a request kills the process (a panic, a segfault,
  `SIGKILL`, out of memory), the next start of the app uploads it from the
  journal. Keep the app-writable journal directory across restarts: a volume
  in Docker, an `emptyDir` volume in Kubernetes.
- **Memory.** On Linux, at 90% of the cgroup memory limit, the SDK uploads
  the requests in flight, before an out-of-memory kill.
- **Revision.** Each capture names its git commit. Without `.git`, pass it:
  `docker build --build-arg REPROIT_REVISION=$(git rev-parse HEAD) .` with
  `ARG REPROIT_REVISION` and `ENV REPROIT_REVISION=$REPROIT_REVISION` in the
  Dockerfile. Without it the app runs and records nothing.
- **No restart.** If a crash must upload also when the process never starts
  again, start the app with `reproit run -- node server.js`. It passes
  signals on and exits with the exit code of the app. Do not use `npx` in a
  container `CMD`: it does not pass `SIGTERM` on.

## What is captured

- A 5xx response, a thrown error, a panic, or a crash.
- An error-level log inside a request (`console.error`, pino, winston,
  `tracing::error!`), also when the app answers 200.
- An assertion, for a wrong result with no error. The response does not
  change: `if (item.stock < 0) reproit.fail("stock went negative");`
- A success with a new path (route, status, and the shape of its calls).

An error group is the error type, the file and function, and the route. Each
group gives at most one capture per minute, also across crash restarts.

## Configure

```toml
[app]
start = "node server.js"            # from package.json or Cargo.toml

[sink]                              # without kind: .reproit/captures/
public_key = "age1pq1..."           # written by init
kind = "s3"                         # s3, gcs, azure, or dir
url = "s3://captures/shop"
endpoint = "http://minio:9000"      # MinIO or another S3-compatible store
retention_days = 30                 # at most 365

[redact]
fields = ["$.email", "$.password", "$.token", "$.phone"]
[compare]
ignore = ["$.updated_at", "header:x-request-id"]   # not compared in replay
[record]
sample = 1.0                        # the part of requests to record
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

## More about fix

When your fix makes a call that the capture does not have, replay stops with
`diverged` and prints the call, its `call_key`, and the command that gives it
a result from a file:

```sh
reproit fix <id> --answer <call_key> paid.json   # {"ok": {"status": 200, ...}}
reproit keep <id> --answer <call_key> paid.json  # save the check with the answer
```

An answer never replaces a recorded call. Each verdict says how it was
proven: `fixed (recorded)`, `fixed (seeded)`, or `fixed (2 answered calls)`.
`reproit fix <id> --set /target/effects/12/result=<json>` changes one value
before replay, with the JSON pointer of `keep --set`. `--debugger` starts
replay under a debugger, and `--rr` records it.

When the fix changes a database or cache call (an atomic update for a race, a
cache invalidation), `check` and `keep` use seeded replay: a temporary
Postgres and Redis in Docker or Podman with the rows that the capture read,
marked `(seeded)`. Concurrent requests run again in their recorded order, 20
times. `reproit check --seeded <id>` forces it: before a fix it must give
`still_fails`. Set `[seeded] migrate` when the app does not create its tables
at startup. Without Docker, set `REPROIT_SEEDED_POSTGRES_BIN` and
`REPROIT_SEEDED_REDIS_SERVER`.

`diverged`, and `incomplete` (seeded replay could read rows that the capture
never read), prove nothing, so `check` always fails on them. After an API
change, a check whose input the new code rejects is `stale`: port it with
`reproit keep <id> --route /todos=/tasks` or `--set <json pointer>=<json>`.

## What leaves your server

**On disk:** the journal (one file per process, `[capture] journal_mib`) holds
the requests in flight and the most recent finished ones, for crash captures.
The spool holds captures that could not upload yet. Both hold only redacted,
encrypted data that only the app user can read. The journal is deleted after
a clean exit. When the disk is full, the SDK stops writing, logs one warning,
and the app runs on.

**Uploaded, only to your sink:** a capture of each failure, crash, and success
with a new path. It holds the request, the response, each dependency call
with its result, the clock and random values, the environment values the app
read, and the earlier requests of the same process. The SDK seals each
capture to `[sink] public_key` (age, with the post-quantum ML-KEM-768 and
X25519 recipient), so only `REPROIT_PRIVATE_KEY` opens it. Without the key, a
reader of the bucket sees only object names, sizes, and times. To rotate, run
`reproit init --rotate-key`, and keep the old key in `REPROIT_PRIVATE_KEY` too
until its captures expire.

**Redaction** runs before anything is written or sent. It replaces with a
keyed mask: credential headers and `[redact] headers`, each value under a
secret name (`password`, `token`, `secret`, `api_key`, `cvv`, and similar),
the `[redact] fields`, environment values (except `NODE_ENV`, `TZ`,
`RUST_LOG`, and `[redact] keep_env`), connection URL passwords, signed
tokens, password hashes, and in any text, also URL-encoded: emails, phone
numbers, US Social Security numbers, and card numbers (13 to 19 digits that
pass the Luhn check, so about 1 in 10 long IDs is masked too). The same value
gets the same mask everywhere, so replay still matches. A name or an address
stays in clear: add a `[redact] fields` rule for it. `keep` refuses a check
that still holds an email, a card, a token, or a key, and lists each stored
field for your review.

**Retention and deletion.** A capture expires after `retention_days`. For
`s3` and `gcs`, `init` sets the bucket lifecycle rule. For `azure` it prints
the rule and the `az` command. For a `dir` sink, the app deletes expired
captures at startup. Keys and sink access: [docs/security.md](docs/security.md).
`reproit remove <id>` deletes one capture, and
`reproit remove <id> --reason <text>` deletes a kept check.
`reproit remove --subject alice@corp.io --dry-run` lists every capture and
kept check that holds a person's masked value, and without `--dry-run`
deletes them. It needs the server's `REPROIT_REDACT_KEY`.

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
| Journal per process | 256 MiB, 64 MiB to 16 GiB |
| Drain of uploads at `SIGTERM` | 5 seconds |
| Capture retention | 30 days, at most 365 |
| Expired captures a `dir` sink deletes at one start | 10,000 |
| Routes that record in full after an unsampled failure | 64, for 10 minutes |
| Seeded replay | 10,000 rows, 20 runs, 120 seconds |
| A `stale` check fails after | 50 commits |

`reproit <command> --help` lists every option, and `reproit mcp` serves the
same commands to agents. The design and its decisions are in
[docs/design.md](docs/design.md).
