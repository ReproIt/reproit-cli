# Repro It design

Status: draft for the clean-room rewrite.

## Product

Repro It saves failures and successes to make software more robust. When a web
server has a bug, a developer or an agent can replay it on their own machine,
fix it, and prove the fix with real traffic.

## Scope

- Web server backends.
- Two SDKs: Rust and TypeScript (Node.js). The engine and CLI are Rust.
- CLI commands, from step 14 (see "Simple product"): `init`, `bugs`, `fix`,
  `keep`, `check`, and `remove`. `mcp` serves the same actions to agents.
  `login` comes with Cloud.
- Replay runs locally and in CI on macOS, Linux, and Windows, with no
  database, network, or secrets. Cloud is optional. Seeded replay (see
  "Seeded replay") is the one exception: it uses a temporary local database.

First release:

| SDK | Server | Dependencies |
|---|---|---|
| Rust | Axum (and other `tower` servers) | `sqlx` Postgres, `redis`, `hyper` clients |
| TypeScript | Express, Fastify | `pg` (Prisma adapters, Drizzle), `redis`, `ioredis`, `undici`, `http` |

Next.js API routes follow.

Out of scope:

- Browser frontends (React, Svelte). The frontend only sends a request ID
  header, so a backend capture links to the user session.
- WebSockets and server-sent events. Replay reports them as `unsupported`.
- A built-in fuzzer. Use an external fuzzer. The SDK captures the failures it
  causes.
- Syscall recording, process snapshots, and CPU feature matching.
- Native addons and worker threads in Node.js. Replay reports them as
  `unsupported`.
- Thread races in Rust. Replay reports a mismatch as `diverged`.

## Reference scenario

All requirements are checked against one app: a todo app with an Axum or
Express backend, a React frontend, Postgres through an ORM, Redis sessions,
JWT login, argon2 passwords, email through a job queue, attachments in S3, and
several containers in production.

## How a bug becomes replayable

A request outcome depends on three things:

1. Inputs from outside the process: the request, dependency responses, clock,
   randomness, timers, and results of secret-based crypto.
2. Async completion order.
3. State: external state (database, cache) and in-memory state from earlier
   requests.

The SDK records 1 and 2 for each operation. External state comes from the
recorded dependency responses. In-memory state comes from a replay of the
startup and of earlier operations. A memory snapshot is not used, because a
new build cannot load memory from an old build.

## Components

| Component | Language | Job |
|---|---|---|
| `reproit-record` | Rust | Record types, canonical encoding, validation, limits |
| `reproit-engine` | Rust | Capture buffer, redaction, call matching, replay serving, virtual timers, compare, minimize |
| `reproit-sdk` | Rust | `tower` layer, `hyper` connector, `sqlx` wrapper, clock, randomness, timers, crypto, tasks |
| `@reproit/sdk` | TypeScript | Global patches and framework middleware. Uses the engine through N-API |
| `reproit` | Rust | The CLI |

The engine is the one implementation of all rules. The SDKs only hook calls and
forward them to the engine.

## Modes

| Mode | Set by | On an SDK error |
|---|---|---|
| `record` | Production default | Fail open: the app continues and the capture is dropped and counted |
| `replay` | `reproit check`, `fix`, and `keep` | Fail closed: the replay stops with a clear result |
| `off` | `REPROIT_MODE=off` | The SDK does nothing |

The SDK must never change application behavior in `record` mode.

## Hooks

### Rust SDK

Rust cannot patch functions globally. The SDK supplies replacements, and a
`clippy.toml` from `reproit init` bans the raw calls with `disallowed-methods`
and `disallowed-types`. The compiler then enforces complete capture.

| Source | Banned | Replacement |
|---|---|---|
| Inbound HTTP | none | `reproit::Layer` (a `tower` layer) |
| Outbound HTTP | none | `reproit::hyper::Connector`. It covers `reqwest`, the AWS SDK, and any `hyper` client |
| Database | `sqlx::Pool::connect` and related | `reproit::sqlx::Pool`. It also covers SeaORM, which uses `sqlx` |
| Redis | `redis::Client::open` | `reproit::redis::Client` |
| Clock | `SystemTime::now`, `Instant::now`, `chrono::Utc::now` | `reproit::time` |
| Randomness | `rand::thread_rng`, `OsRng`, `getrandom`, `Uuid::new_v4` | `reproit::rand`, `reproit::uuid` |
| Timers | `tokio::time::sleep`, `interval`, `timeout` | `reproit::time::sleep`, and related |
| Tasks | `tokio::spawn` | `reproit::spawn` |
| Environment | `std::env::var` | `reproit::env::var` |
| Secret crypto | `jsonwebtoken::decode`, `argon2` verify | `reproit::crypto` wrappers |

Diesel is synchronous and not `sqlx`, so it needs its own wrapper later.

Build without a database: `sqlx::query!` macros need `cargo sqlx prepare` and
`SQLX_OFFLINE=true`. `reproit init` sets this up.

### TypeScript SDK

One import, `import "@reproit/sdk/register"`, patches:

- Clock and timers: `Date`, `performance.now`, `setTimeout`, `setInterval`.
- Randomness: `Math.random`, `crypto.randomUUID`, `crypto.getRandomValues`,
  `crypto.randomBytes`.
- Outbound HTTP: `undici` (which backs `fetch`), `http`, and `https`.
- Drivers: `pg`, `redis`, and `ioredis`. These cover Prisma with driver
  adapters, Drizzle, and Knex on Postgres. `mysql2` and `mongodb` come in
  step 15, through "Driver adapters".
- Secret crypto: `jsonwebtoken`, `jose`, `bcrypt`, and `argon2`.
- Environment: `process.env`.

Middleware for Express, Fastify, and Hono captures inbound requests.

### Driver adapters

Each new database or queue must be a small adapter, not a change across the
engine. Today `Call::Database` holds only `sql` and `params`, and seeded
replay knows Postgres and Redis by name. Step 14 sets this contract:

- `Call::Database` gets a `system` field, an enum (`postgres`, `mysql`,
  `sqlite`, `mongodb`, `redis`, later `sqs` and `kafka`). The statement is
  text for SQL systems and canonical JSON for document and queue systems.
- An adapter does only three things: it turns a library call into a `Call`,
  it turns the library result into a `Value`, and in replay it turns a
  `Value` back into the library result type. It has no matching,
  redaction, call key, journal, or upload code. The engine owns those for
  every system.
- Seeded replay is an optional second part of an adapter: how to start the
  temporary server and how to write recorded rows into it. A system with no
  seed part still replays from recorded results, and a capture that needs
  seeding reports `unsupported (seeded)`.
- The compat matrix gets one entry for each adapter, at its oldest and
  newest supported library version.
- Done when `pg`, `sqlx`, `redis`, and `ioredis` use the contract with no
  behavior change, and an adapter needs no edit outside its own file, its
  enum value, and its matrix entry.

Step 15 proves the contract with `mysql2` and `mongodb` in TypeScript and
`sqlx` MySQL in Rust. Each must fit the rules above. If one does not, the
contract changes before the next adapter.

## Dependencies and secrets in replay

A database is the main example. Developer code in Rust:

```rust
let pool = reproit::sqlx::PgPool::connect(&reproit::env::var("DATABASE_URL")?).await?;
```

| Step | Record (production) | Replay (sandbox) |
|---|---|---|
| `env::var("DATABASE_URL")` | Returns the real value. The capture stores a digest | Returns the digest |
| `connect` | Opens the real pool. Records `connected` | Opens no socket. Returns a replay pool |
| Each query | Runs it. Records SQL, parameters, and rows | Matches SQL and parameters. Returns recorded rows |
| A query with no recording | Not possible | Stops with `diverged: <sql>` |

Secrets used in computation follow the same rule. In replay, JWT verify,
password verify, and HMAC return the recorded result. The real secret is never
needed. Signing calls return the recorded output.

Outbound HTTP, Redis, and S3 work the same way through their hooks.

## Operations

An operation is one unit of work with its own capture:

| Kind | Example |
|---|---|
| `startup` | Boot: config, environment, migrations, first connections |
| `http` | One inbound request |
| `job` | One queue message handled by a worker (email send) |
| `task` | One spawned task that outlives its request |
| `cron` | One scheduled run |

A child operation stores the ID of the operation that caused it.

## Record format

```text
Capture
  id, label: Failure | Success
  revision, runtime, sdk_version, request_id
  startup: Operation
  prefix: [Operation]           // earlier operations in this process
  target: Operation             // the operation under test
  expected: Outcome

Operation
  kind: Startup | Http | Job | Task | Cron
  parent: Option<OperationId>
  input                         // request, message, or schedule
  effects: [Effect]             // in completion order
  outcome: Outcome

Effect
  seq, kind: Http | Database | Cache | Clock | Random | Timer | Env | Crypto | Spawn
  call_key                      // digest of the call content
  call, result

Outcome
  status, body_digest, error: Option<ErrorIdentity>
```

## Capture

- **Failure:** a 5xx status, a thrown error, an unhandled rejection or panic, a
  failed job, or a timeout. Every failure is captured, with a rate limit per
  error identity.
- **Assertion:** the app calls `reproit::fail("negative balance")` (Rust) or
  `reproit.fail("negative balance")` (TypeScript) for a bug that does not
  raise an error. The capture is a failure. It is a soft assertion: the
  response does not change.
- **Error log:** an error-level log inside an operation is a failure:
  `tracing::error!` in Rust, and `console.error`, pino, and winston in
  Node.js. This catches an error that the app catches, logs, and turns into a
  200 or 4xx. `[capture] error_logs = false` turns it off.
- **Success:** a success is uploaded only when its path is new. The path is
  the route, the status, and the sequence of call kinds and call keys with
  values removed. A repeated path is not uploaded again, so storage follows
  the number of distinct behaviors, not the traffic. A budget per interval
  still bounds the uploads.
- **Prefix:** each process keeps a bounded ring buffer of recent operations. A
  failure capture includes it. So every sampled operation is recorded in
  memory. `[record] sample` decides which inbound HTTP requests are sampled
  (decision 175). Upload sampling decides what is uploaded.
- **Error identity:** the error type, the file and function of the first
  stack frame in application code, and the route or job name. The line is
  shown, but grouping and rate limits do not use it (decision 178).
- **Revision:** the build embeds the git SHA. `reproit init` adds this to the
  build. A capture without a revision is rejected. A missing or invalid
  revision never stops the app: `record` mode fails open, prints one warning
  that names `REPROIT_REVISION`, and makes no captures.
- **Inbound bodies** are stored in full up to their limit, because replay must
  send them again. A larger body marks the capture `incomplete`.
- **Outbound bodies** (an S3 upload) above their limit are stored as a digest
  only. Matching uses the digest, so the call still replays.
- **Overhead:** a benchmark of the reference scenario in CI measures the p99
  latency added by `record` mode. The initial target is at most 5 percent for
  the Rust SDK and at most 10 percent for the Node.js SDK, at concurrency 8
  (decision 47). The Rust p99 gate must pass. The Node.js p99 result is
  reported, and Express is a known gap against it (decisions 47 and 84),
  because its run-to-run swing is larger than the target.
- **CPU cost:** each step reports the process CPU per request that `record`
  mode adds over `off` mode, in both SDKs, because it is steadier than p99.
  This is the regression gate: a step must not add more than 25 us per
  request over the previous step, unless the decisions log gives the reason
  and the owner accepts it. The crash journal adds about 19 us
  (Axum) and 14 us (Express). That cost is accepted, because it is the price
  of a capture that survives a crash (decision 83).

## Privacy

- Redaction runs in the engine before data is written or sent. This includes
  the journal and the spool on the server's disk (see "Journal").
- Default rules: a header denylist (`authorization`, `cookie`, `set-cookie`,
  and others), environment values, and connection strings.
- Redaction also masks emails, phone numbers, and SSNs by their shape, in
  free text and in URL-decoded values (decision 176).
- The journal is sealed at rest with a key for each process. Each record keeps only its kind, its operation token, and its
  subject masks in clear. With `[sink] public_key`, the header also holds the
  record key sealed to it, so a crash whose journal key is gone is uploaded
  as a sealed crash object that only `REPROIT_PRIVATE_KEY` opens (decision
  176).
- A journal in the plain format from before decision 176 is not read. An
  ended one is deleted like any other file that is not a journal (decision
  193).
- `reproit init` asks for body field rules (for example `$.email`). A redacted
  value becomes a stable digest, so matching still works.
- `reproit remove` and the sink support deletion of captures on request.
  With `REPROIT_REDACT_KEY`, masks are stable per deployment, each upload
  indexes the masked identities it holds, and `reproit remove --subject`
  erases one person (decision 168).
- Every capture is sealed to `[sink] public_key` before it is written or
  uploaded, and only `REPROIT_PRIVATE_KEY` opens it, because a capture holds
  the raw random values that replay needs (decision 166). `keep` replaces
  those values with fresh ones before it writes a check (decision 167).
- `reproit init --rotate-key` writes a new `[sink] public_key`, so the SDK
  seals only to the newest key, and prints the new private key once. It does
  not change `REPROIT_REDACT_KEY`. `REPROIT_PRIVATE_KEY` holds one or more
  private keys, separated by whitespace, and every reader of sealed data (a
  capture, a sealed crash object) opens it with any of them. The old key
  stays there until the captures sealed with it expire.
- Kept checks are committed to git, so `keep` scans them for unredacted
  emails, tokens, and keys and refuses to write a match. It prints the stored
  fields for review.

## Upload sink

Production containers are short-lived, so captures leave the process at once.
The SDK sends them to a sink:

- Repro It Cloud, or
- The user's own storage on any cloud or self-hosted: S3-compatible, Google
  Cloud Storage, Azure Blob Storage, or a directory (see "Sinks and
  credentials").

The SDK buffers and retries within fixed limits. A capture that still fails to
upload goes to the disk spool (see "Capture in any deployment"). `reproit bugs`,
`fix`, and `keep` read from the configured sink.

## Capture in any deployment

Goal: wherever a person deploys the app, a bug gives a capture that
`reproit check` reproduces. This includes a bug that kills the process. The
design depends on no cloud provider and no orchestrator. It uses only a
process, a writable directory, and on Linux the cgroup v2 files. So it works
the same on any cloud VM, any container platform (Kubernetes, ECS, Nomad,
Fly, Render, Cloud Run), and a self-hosted machine under systemd or Docker.

### Journal

- The SDK keeps the in-flight operations and the prefix ring buffer in a
  memory-mapped journal file, not only in heap memory. The operating system
  keeps the file contents when the process dies, also after `SIGKILL`, a
  segfault, or an out-of-memory kill.
- Each effect is appended to the journal before the hook returns. An operation
  that finishes is marked done. An operation with no done mark after the
  process ended is a crash.
- A fatal error that the process can still see (a Node.js uncaught exception, a
  Rust panic with `panic = "abort"`) writes its error identity to the journal
  synchronously before the process exits.
- Location: `REPROIT_JOURNAL_DIR`, default `.reproit/journal/` in the working
  directory. The journal is bounded (see "Limits").
- Size: `[capture] journal_mib` sets the size, from 64 MiB to 16 GiB, default
  256 MiB. The journal also keeps a ring of finished operations, because a
  crash capture takes its prefix from it. A larger journal keeps a longer
  prefix history. At about 10 KB per operation and 100 operations per
  second, 256 MiB holds about 4 minutes and 4 GiB about 1 hour.
- Privacy: the journal and the spool hold only redacted data. Redaction runs
  in the engine before a record is written, for both SDKs (the Node.js SDK
  sends each record to it). Then the record is sealed (decision 176). The
  files are readable only by the app user
  (mode `0600` on Unix, an owner-only ACL on Windows). After a clean exit with
  no crash and an empty spool, the journal file is deleted.

### Crash reports

The deploy needs no wrapper. The SDK does the two jobs that a crash needs:

- At startup, the SDK reads the journal and uploads the crashes of the
  previous process. This works when the restart keeps the journal
  directory: a VM, systemd, or a Kubernetes `emptyDir` volume.
- On Linux, the SDK reads the cgroup v2 `memory.current` and `memory.max`
  files on its own thread (engine `memory::watch`, through
  `Recorder::watch_memory`). When memory use reaches 90% of the limit, it
  uploads the unfinished operations at once as `memory_pressure` captures. A
  Kubernetes OOM kill can stop every process in the container, so this
  upload must happen before the kill. The SDK first writes each capture to
  the spool on disk (a rename), and then writes a pressure mark for each
  reported operation in the journal, so the next start does not report the
  same operation again as a crash. A kill between the two steps can give
  the operation twice, but never loses it. The spool sends the capture at
  once, or at the next start after a kill.

### Spool and shutdown

- A capture that fails to upload after its retries goes to a bounded disk
  spool in the journal directory. The SDK retries the spool in the background
  and at the next start. When the spool is full, the oldest capture is
  deleted and the drop count increases.
- On `SIGTERM`, the SDK stops new uploads from starting, and drains the upload
  queue for at most 5 seconds. Then it writes the remaining captures to the
  spool.

### Sinks and credentials

Repro It has no preferred cloud. Each sink kind uses the standard credentials
of its platform, so a deployment needs no fixed keys where the platform gives
an identity.

| `kind` | Covers | Credentials |
|---|---|---|
| `s3` | AWS, and S3-compatible stores: MinIO, Ceph, R2, Backblaze B2, Wasabi, DigitalOcean Spaces | The AWS order: environment variables, web identity (EKS), the ECS container endpoint, EC2 IMDSv2, the shared profile. Other stores use the environment variables. |
| `gcs` | Google Cloud Storage | Application Default Credentials: a key file from `GOOGLE_APPLICATION_CREDENTIALS`, or the metadata server (GCE, GKE, Cloud Run). |
| `azure` | Azure Blob Storage | A SAS token or account key from the environment, or a managed identity from Azure IMDS (VMs, AKS, Container Apps). |
| `dir` | Self-hosted: a local disk, NFS, or any mounted volume | The file permissions of the process. |

- The Node.js SDK uploads through the engine, so it uses the same code.
- The CLI reads captures from the same sink kinds for `bugs`, `fix`, `keep`,
  and `check`.
- Each kind uses the same object layout (see "Implementation details").

### Replay of a crash

- The capture stores the crash kind: `unknown` for a crash that the next
  start found, or out of memory for a memory pressure capture. It also
  stores the memory limit, and for memory pressure the peak memory.
- Replay runs the crashed operation after its prefix. The result is
  `still_fails` when replay ends with a crash of that kind in the same
  operation (any crash for `unknown`), and `fixed` when the operation
  completes.
- Out of memory: replay measures the peak memory of the replayed operation,
  and fails it when the peak reaches the recorded limit. This works on all
  three operating systems without a cgroup.

## Project configuration

`reproit init` detects the framework and writes `reproit.toml`:

```toml
[app]
build = "cargo build --release"
start = "./target/release/todo"
port = 8080

[sink]
kind = "s3"
url = "s3://acme-captures/todo"

[compare]
ignore = ["$.updated_at", "header:x-request-id"]

[redact]
fields = ["$.email", "$.password"]
```

It also writes `clippy.toml` (Rust) or adds the register import (TypeScript),
and sets up offline `sqlx` builds.

## Replay isolation

Replay runs as a normal process on the developer's machine or CI runner. The
engine serves all hooked I/O, so isolation only has to stop an unhooked call
from reaching a real system. There are two layers:

1. **No real secrets.** In replay, every environment value is its recorded
   digest. An unhooked call has no real host, password, or token.
2. **No network.** The CLI starts the app in an OS sandbox that allows only
   the CLI socket:

| Host | Sandbox | Privileges |
|---|---|---|
| Linux | User and network namespace | None |
| macOS | `sandbox-exec` profile that denies outbound network | None |
| Windows | AppContainer without network capabilities | None |

If the sandbox cannot start, `check` fails with a clear error.
`--no-sandbox` is allowed for local debugging, and the result is labeled
`unsandboxed`. CI always uses the sandbox.

Docker is used only when the project start command already uses it. It is
also the path for an app that builds only on Linux. A microVM is reserved for
hosted replay.

## Replay

1. `reproit check` runs the build command, then starts the app with
   `REPROIT_MODE=replay` and a socket to the CLI.
2. The engine serves the startup operation, then the prefix, then the target.
3. Each hooked call is matched by `kind` and `call_key`. Ties are resolved by
   recorded order. In TypeScript, completions are delivered in recorded order.
4. Timers are virtual. They fire at once, in recorded order.
5. Schema migrations at startup are no-ops, because the database is replayed.
6. A call with no recording stops the replay with `diverged: <call>`. The live
   system is never used. `check` always fails on `diverged` and on
   `incomplete`. The output names the call kind, target, and `call_key`.
   `check` and `keep` print the `reproit keep <id> --answer <call_key>
   <file>` command. `fix` prints `reproit fix <id> ... --answer <call_key>
   <file>`, with the flags that it got. An answer is used only for its call
   key, and never replaces a recorded call (decision 178).
7. A child operation (job, task) is replayed with its parent when the capture
   contains it.

## Compare

| Label | Results |
|---|---|
| Failure | `fixed`, `still_fails`, `different_failure`, `diverged`, `incomplete`, `unsupported` |
| Success | `same`, `changed`, `diverged`, `incomplete`, `unsupported` |

Clock and randomness are replayed, so most output noise is gone. For the rest,
`[compare] ignore` lists JSON paths and headers.

Every verdict that `fix`, `keep`, and `check` print says how it was proven:
`fixed (recorded)` for strict replay, `fixed (seeded)` for seeded replay,
and `fixed (2 answered calls: <names>)` when answers filled calls that the
capture did not record. Seeded replay with answers gives
`fixed (seeded, 2 answered calls: <names>)`. JSON keeps the bare label in
`verdict`, with `seeded` and `answered` beside it.

`keep` on a `changed` success records the new outcome as expected. This is how
an intended behavior change is accepted.

`keep` on a `fixed` failure also stores the new outcome as expected. The
failure then becomes a positive check too: a later change that turns it into
a wrong success is reported as `changed`.

A success baseline records current behavior, not correct behavior. `same`
means "not changed by accident". A success that was always wrong needs an
assertion.

## Two sides of a check

| Side | Source | Meaning |
|---|---|---|
| Should not happen | Failure captures, assertions | Must stay `fixed` |
| Should happen | Success captures, fixed failures | Must stay `same` |

A check passes only when both sides pass.

## Seeded replay

Strict replay serves only recorded calls. A fix for a logic bug (an atomic
update for a race, a cache invalidation) changes the database calls, so
strict replay gives `diverged` and cannot prove the fix. A trial with three
outside stacks showed this is the normal case for logic bugs, not a rare one.
Seeded replay runs the fixed code against a real temporary database that
holds the recorded state.

- **When:** `check` runs seeded replay automatically when strict replay
  diverges at a database or cache call. `check --seeded` forces it. A
  divergence at any other call (HTTP, clock, crypto) stays `diverged`.
- **Database:** a temporary Postgres and Redis of the recorded major
  version. `check` uses Docker or Podman when available, else the binaries
  from `[seeded]` in `reproit.toml`. They listen on a Unix socket inside the
  sandbox directory. The network stays off.
- **Schema:** the app's migrations run at startup. In seeded replay they are
  not no-ops.
- **Rows:** the SDK records, for each column of a query result, the table and
  column it came from (the Postgres row description gives both). `check`
  inserts each recorded row once, by primary key, with foreign key checks
  off. A column that was not read gets its default, or a typed zero value
  when it is `NOT NULL`. A computed column (`count(*)`) has no table, so it
  is not seeded.
- **Cache:** each recorded Redis read is seeded as a key with its value and
  the remaining TTL.
- **Other calls:** HTTP, the clock, randomness, the environment, and crypto
  still come from the recording, matched by call key. A new call of these
  kinds gives `diverged`.
- **Concurrency:** operations that overlapped in the recording run at the
  same time, and their database and cache calls run one at a time. The
  first run uses the order in which the app got the replies. Each later run
  corrects that order from the live results (decision 178). A capture with
  overlap runs 20 times. The result is `fixed` only when every run passes,
  and `still_fails` when any run fails.
- **Verdict:** the same labels as strict replay, marked `(seeded)`, so an
  agent and CI know the proof used a real database and not the recording. A
  result that depends on a value that could not be seeded is `incomplete`.

Proving a fix for a wrong result with no error:

1. Add an assertion that detects the bug, for example
   `reproit::fail("summary is stale")` when the cached summary differs from
   the database.
2. Run `check` on the captured request before the fix. It must give
   `still_fails`. This proves the assertion sees the bug.
3. Make the fix. `check` must give `fixed`.
4. Keep the capture. The assertion stays in the code and guards later
   changes.

## Packaging

- The Rust crate is published as `reproit`, so the name matches
  `reproit::` in code and in the README.
- `@reproit/sdk` ships prebuilt native binaries for Linux (x64 and arm64,
  glibc and musl), macOS (x64 and arm64), and Windows (x64), one optional
  package per platform (decision 136). An install never compiles Rust.
- Every build has its own version, `0.1.0-dev.<UTC time>`, and a version is
  never published twice (decision 195). `reproit --version` prints
  `reproit <version> (build <commit>)`.
- npm is the one way to get the CLI: `npx reproit` in a Node.js app, and
  `npm install -g @reproit/sdk` for a Rust app (decision 195).
- When the platform package is missing, the SDK prints one error that names
  the package and the fix, and the app runs with nothing recorded. The
  launcher and `reproit init --check` fail with the same message.
- `reproit init` reads the start command from `package.json` (`scripts.start`,
  then `main`) or from `Cargo.toml`. It never guesses a path.
- The README is the complete guide for a new user: install, the Rust
  dependency wrappers, the revision in a container build, assertions for
  business rules, `run`, sinks, and the `check` workflow.
- `keep` of a success with a known path names the kept check that already
  covers that path.

## Simple product

From step 14, a user learns six commands. Every other action is a flag of
one of them, or happens on its own.

| Command | Job | Replaces |
|---|---|---|
| `reproit init` | Asks for the bucket, makes the seal key and the mask key, adds the SDK to the code, and runs the coverage and sink check. It ends by printing the one secret to set on the server. | `init --check`, key setup |
| `reproit bugs` | Lists failure groups, newest first, with counts and routes. | `list`, `triage` |
| `reproit fix <id>` | Pulls the capture, replays it, and prints the verdict with the `diff` clues. When replay stops at an unrecorded call, it prints the call and the `--answer` flag to give it. Run it again after each edit. | `debug`, `diff`, `port`, `minimize` |
| `reproit keep <id>` | Saves the replay as a check, after the privacy scan and review. | `keep`, `port` writes |
| `reproit check` | Runs the kept checks in CI. | no change |
| `reproit remove` | Deletes a person's data (`--subject`) or a check. | no change |

What happens on its own:

- **Deploy needs no wrapper.** The SDK reads the cgroup memory files itself
  and uploads at 90% (see "Crash reports"). After a crash, the next start
  uploads it from the journal. The README tells Kubernetes users to put the
  journal on an `emptyDir` volume. A crash of a process that never starts
  again gives no capture.
- **Retention.** `init` sets a bucket lifecycle rule for `s3` and `gcs`,
  and prints it for `azure` (see "Storage"). For the `dir` sink, the SDK
  deletes expired captures at startup. `prune` is removed.
- **`want` is removed** with its wanted prefix and its polling of the sink.
  A wrong result with no error is captured through a soft assertion. The
  finished operation ring stays, because a crash capture takes its prefix
  from it.

## Adoption

A team adopts Repro It only when setup is short, the coverage is clear, and
it can trust what leaves its servers.

- **Rust setup by `init`:** `reproit init` makes the code edits that the Rust
  SDK needs: `sqlx`, `redis`, and `reqwest` types to their `reproit::`
  wrappers, `std::env::var` to `reproit::env::var`, `tokio::spawn` to
  `reproit::spawn`, `axum::serve` to `reproit::serve`, the layer, and
  `clippy.toml`. It finds each call from the spans that the clippy ban list
  reports, so the edits are complete by the same rule that CI enforces. It
  prints the diff and applies it only after confirmation. `--dry-run` only
  prints.
- **TypeScript setup by `init`:** it adds the `register` import and the
  middleware for the detected framework.
- **Coverage check:** `reproit init` ends with a check that reads the
  lockfile and lists each dependency as hooked, hooked but outside the
  tested versions, or not hooked. It exits 1 when a dependency that does I/O
  is not hooked or a sink step fails. `reproit init --check` runs only the
  check and writes nothing, so CI can enforce coverage.
- **Tested versions:** CI tests each hooked library at its oldest supported
  and newest version. The README table of supported libraries comes from that
  CI matrix.
- **Library drift:** when a Node.js library changes so that a patch cannot
  attach, the SDK does not patch it, logs one warning, and marks captures
  that use it `incomplete`. It never changes app behavior.
- **What leaves your server:** the README has a section that lists exactly
  what is stored on disk, what is uploaded, where it goes, how it is
  redacted, and how to delete it.

The adoption trial (decision log, step 13) rejected Repro It because the
first sink setup failed. These rules make the first setup work:

- **S3 endpoint:** the `s3` sink reads the endpoint from `[sink] endpoint`,
  then `AWS_ENDPOINT_URL_S3`, then `AWS_ENDPOINT_URL`, then AWS. The region
  comes from `[sink] region`, then `AWS_REGION`, then `us-east-1`. A non-AWS
  endpoint uses path-style URLs. The README shows a MinIO example.
- **Errors name the target:** every sink error names the kind, the host, the
  bucket, the operation, and the HTTP status, and gives one hint for the
  common cause. For example: `PUT https://s3.us-east-1.amazonaws.com/
  reproit-captures: 403 AccessDenied. For MinIO or another S3-compatible
  store, set [sink] endpoint.`
- **`reproit init` tests the sink:** it takes the sink URL from `--sink`, or
  asks for it on a terminal. Its check writes, reads, lists, and deletes one
  test object, and prints the result of each operation. A team sees a sink
  problem at setup, not after the first bug.
- **The app reports sink health:** at startup, `record` mode makes the same
  test once in the background and logs one line with the result. It never
  blocks or fails the app.
- **TLS roots built in:** the engine includes the Mozilla root certificates
  and also uses the system store. A slim container image needs no CA
  package.
- **Small install:** `@reproit/sdk` installs only the native binary for the
  current platform, as optional dependencies per platform (the `napi-rs`
  layout). It does not ship every binary in one package.
- **Disk full:** when the journal or spool cannot be written, `record` mode
  stops capturing, logs one warning, and the app continues. Capturing
  resumes when space returns.
- **The first loop in the README:** a "Quickstart" section runs with no
  cloud: `examples/quickstart` with Postgres in Docker, a `dir` sink, and
  one planted bug, through `init`, `bugs`, `fix` (`still_fails`), a one-line
  fix, `fix` (`fixed`), `keep`, and a passing `check`.
  `examples/quickstart-test.sh` runs the shell blocks of that section as
  written, so the README cannot drift from the product.

## API changes

After a large API rework, some kept checks no longer apply.

- **`stale` result:** the input is rejected (404, 400, or a validation error),
  or replay diverges at a call that the rework changed.
- **Policy:** `[check] block` in `reproit.toml` lists the results that fail
  the check. The default is `still_fails`, `different_failure`, and `changed`.
  `stale` is a warning.
- **Porting:** flags of `reproit keep <id>` let a developer or agent rewrite
  the input and remap recorded calls to the new API, then replay it:
  `--route` renames a path prefix in every recorded request, `--set` changes
  one JSON pointer in the capture, and `--answer` fills in a call where
  replay stopped. The ported check stores a diff to the original, so the
  reviewer sees the translation.
- **Expiry:** a check that stays `stale` for more than 50 commits fails the
  check until it is ported or removed with `reproit remove <id> --reason`.

## Debugging

Replay is deterministic, so every rerun reaches the same point. `reproit fix
<id>` replays one capture, and its flags give the debugging tools.

| Tool | Command |
|---|---|
| Debugger | `reproit fix <id> --debugger` starts replay under `lldb` (macOS), `gdb` (Linux), `cdb` (Windows), or the command in `REPROIT_DEBUGGER` (Rust), or under `node --inspect` (TypeScript) |
| Reverse debugging | `reproit fix <id> --rr` records the replay with rr. Linux only |
| Perturbation | `reproit fix <id> --set /target/effects/12/result=...` changes one value of the capture before replay, such as a row, the clock, or an HTTP response. It takes the JSON pointer of `keep --set` |
| Unrecorded call | `reproit fix <id> --answer <call_key> <file>` fills in the call where replay stopped |
| Logging | Add print statements and rerun. Any code change works if the dependency calls stay the same |

## Root cause

A capture is evidence, not only a test. `reproit fix` shows what is
different about the failing requests.

- `reproit fix <failure>` replays the capture, then finds the success of the
  same route whose path is closest, and prints the first differences: input
  fields, rows of a database result, and dependency responses. For example,
  every failure got `discount: null` from the coupons query, and the success
  got a number.
- `reproit fix <error-identity>` (16 hex characters) compares all failures
  of one error identity with the successes of the same route, and prints the
  values that all failures share and no success has. It does no replay.
- `reproit fix <failure> --no-replay` prints only the differences, with no
  replay.
- The differences come only from stored captures.
- Redacted values compare by digest, so the diff shows that values differ but
  not the values.

## Agent tools

`reproit mcp` exposes the operations of the CLI as tools: `bugs`, `get`,
`fix`, `keep`, `check`, and `remove`. The CLI also prints machine-readable
output with `--json`.

## Minimize

- **Prefix:** delta debugging removes earlier operations. A step is kept only
  if replay gives the same failure.
- **Input body:** delta debugging on JSON fields, with the same rule. A step
  that causes `diverged` is rejected.
- **Success corpus:** keep one capture for each route, status, and effect-kind
  signature.

## Storage

- Raw captures stay in the sink, or in `.reproit/captures/`, which git ignores.
- Retention: a capture in the sink expires after 30 days. `[sink]
  retention_days` changes the value, up to 365 (decision 168). No command
  deletes expired captures. The sink itself does it:
  - For `s3` and `gcs`, `reproit init` sets the bucket lifecycle rule with
    the credentials of its machine (`PUT ?lifecycle` for `s3`, a `PATCH` of
    the bucket `lifecycle` for `gcs`). The rule expires `captures/` after
    the retention days, and the `subjects/` index and `triaged/` (data from
    the removed triage) after 365 days. It refuses to replace a bucket rule
    that Repro It did not write, and prints the rule to merge. When it
    cannot set the rule, it prints the rule and the error.
  - For `azure`, a lifecycle policy needs Azure Resource Manager, not the
    data credentials of the sink. `reproit init` prints the rule and the
    `az storage account management-policy create` command that applies it.
  - For `dir`, and for `.reproit/captures/` when no sink is set, the SDK
    deletes expired captures at each start, on its own thread, at most
    10,000 each time. The SDK cannot open a sealed capture, so it reads the
    capture time from the capture ID.
- A kept check is the minimized, redacted capture in `reproit/kept/<id>.json`.
  It is committed, so CI and every developer can run it without an account.

## Limits

All limits are explicit and tested at the boundary. Initial values:

| Limit | Value |
|---|---|
| Request or response body | 256 KiB |
| Effects per operation | 1,024 |
| Prefix ring buffer per process | 64 operations, 4 MiB |
| Child operations per capture | 16 |
| Capture file | 8 MiB |
| Upload buffer per process | 16 captures, 32 MiB |
| Upload retries per capture | 3 |
| Journal file per process, with the ring of finished operations | 256 MiB default, 64 MiB to 16 GiB with `[capture] journal_mib` |
| Capture retention in the sink | 30 days |
| Largest `[sink] retention_days`, and the life of `subjects/` and `triaged/` in the lifecycle rule | 365 days |
| Expired captures the SDK deletes from a `dir` sink at one start (`EXPIRED_CAPTURES`) | 10,000 |
| Route boost after a failure that was not sampled (`SAMPLE_BOOST`) | 10 minutes |
| Routes boosted at the same time (`BOOSTED_ROUTES`) | 64 |
| Crash captures per crash group, per journal directory | 1 per minute |
| Crash groups in the crash limit file (`CRASH_GROUPS`) | 1,024 (64 KiB) |
| JSON text that redaction reads (`JSON_TEXT_BYTES`, `JSON_TEXT_DEPTH`) | 256 KiB, 64 levels |
| Function names kept per process (Rust SDK) | 1,024 sites |
| Answer file for `keep --answer` and `fix --answer` | 1 MiB |
| Files that `init --check` scans for file reads | 5,000, 1 MiB each |
| Subjects per capture | 4,096 |
| Captures one `remove --subject` deletes | 100,000 |
| SQL text read for parameter names | 16 KiB |
| `REPROIT_REDACT_KEY` length | 32 bytes or more |
| Disk spool per process | 64 MiB |
| Upload drain on `SIGTERM` | 5 seconds |
| Memory pressure threshold | 90% of the cgroup limit |
| Failure captures per error identity | 1 per minute |
| Kept checks per repository | 10,000 |
| Minimizer replays per capture | 256 |
| Seeded rows and cache keys per capture | 10,000 |
| Seeded runs of a capture with overlap | 20 |
| Seeded replay time per capture | 120 seconds |
| Success paths remembered per process | 4,096 |
| Differences listed by `fix` | 20 |
| Fields `fix` reads from one capture for its differences | 4,096 |
| Captures `fix` compares for its differences, on each side | 256 |

## Known limits

- Accepted gaps of step 13 (owner, decision 178): the slim image test
  (`node:22-bookworm-slim` with no `ca-certificates`) proves only the HTTPS
  connection to real AWS S3, with test keys and a 403 answer. No object was
  uploaded. Record, engine, and the CLI were 16,934 lines against the
  budget of 11,500 when the owner accepted this, were 18,389 after
  decision 178, and are 21,250 at the end of step 13 (decision 149). Step 14
  brings them back.
- A fix that makes a new HTTP call or reads an environment variable that the
  capture did not read stops replay with `diverged: <new call>`, and `check`
  fails. `reproit keep <id> --answer <call_key> <file>` fills in the call,
  and every verdict of that check lists it as an answered call. A new
  database read in seeded replay that can find rows the capture never read
  takes rows as its answer. A write, a cache read, and a new crypto, clock,
  random, timer, or spawn call take no answer (decision 178).
- Seeded replay learns the database order of overlapping calls from their
  results. A race whose calls give equal results in any order, or that
  needs more corrections than 20 runs allow, can pass every run.
- A database answer adds rows to one table only, the table of the read
  where seeded replay stopped, and that table needs a primary key. A read
  that joins other new tables stops again at the next one. A computed
  column over rows that the capture read only in part, and a failed read,
  take no answer. A read that the capture holds takes no answer (decision
  183).
- Seeded replay seeds a read row only when it knows the primary key. The
  read selects the key, binds it with `column = $n`, or finds the row by
  another unique key that a recorded row with the primary key also holds.
  A read by a column that is not a unique key, and a read whose rows have
  no known key, give `incomplete` with what to change in the query. Such a
  capture cannot prove a fix. After the query changes, the failure must be
  recorded again (decision 183). A `SELECT` that the capture holds and
  that gives its recorded result at its place needs no key (decision 186).
- A prefix read that gives another result than the recording, and that
  can reach rows that the capture never read, makes the capture
  `incomplete`. This is true also when its request has nothing to do with
  the target. Seeded replay cannot skip the request, because the request
  can change state in process memory that the target reads. `keep` drops
  prefix requests that the failure does not need (decision 186).
- The null and type rules apply only to a one-table `SELECT` term
  `column = $n`. An `UPDATE` or `DELETE` by a null key, `id IS NULL`, and
  `id = ANY($1)` still give `incomplete`. The type rule knows only integer
  and `uuid` columns (decision 186).
- A read by a key that the capture found absent is complete only when that
  empty read finished before the first captured operation with a write
  started. A `SELECT` that calls a function that writes is not seen as a
  write (decision 186).
- With Docker or Podman running, `[seeded] postgres` and `redis` in
  `reproit.toml` are not used. `REPROIT_SEEDED_POSTGRES_BIN` and
  `REPROIT_SEEDED_REDIS_SERVER` are used (decision 186).
- Only a simple one-table `SELECT` binds a key. `sku = $1::text`,
  `lower(email) = $1`, `$1 = sku`, `sku IN ($1)`, `sku = ANY($1)`, and a
  key inside `OR` bind nothing (decision 183).
- Seeded replay cannot replay a database or cache outage. A run whose
  server or connection fails is an error, not a verdict. A server that
  restarts during a run and then answers again is seen only through a call
  that failed (decision 183).
- The printed `keep` and `fix` commands quote arguments for a POSIX shell.
  On Windows `cmd`, a quoted argument must be typed again.
- A file read is not recorded. Replay reads the file on the replay machine,
  or fails when it is not there, usually as `different_failure` at startup.
  `init --check` warns about each file read that it finds in the app source,
  with the file and line. A read through a library or a dynamic call is not
  found (decision 178).
- A Rust build with no line tables (the release default) gives no function
  name. Its errors group by file, so two errors of one type in one file and
  route are one group. `debug = "line-tables-only"` gives the function. An
  anonymous JavaScript function also groups by file and route.
- Captures made before decision 178 have no function. They form their own
  group, apart from new captures of the same bug.
- The crash limit holds across restarts only when the journal directory
  stays. Sealed crash objects have a sealed route, so the next start uploads
  one per minute, for the first unfinished operation only.
- A library that reads an environment variable once, on its first use,
  diverges when that first use was in an operation that the capture does
  not hold (decision 174).
- In Node.js replay, a variable that Node.js itself reads comes from the
  minimal replay environment, not from the recording (decision 174).
- Without `[sink] public_key`, a crash whose journal key is gone gives no
  capture. No one can
  open its journal, so the next start prints one line and deletes it.
- A sealed crash object holds at most `CAPTURE_BYTES`. The startup and the
  crashed operation go first, then the newest ended operations that fit.
  When the startup and the operation alone are larger, the crash gives no
  capture.
- A crash is reported as `unknown`, with no signal, exit code, or peak
  memory: the next start cannot see how the process ended. A memory
  pressure capture has the limit and the peak.
- A crash of a process that never starts again gives no capture. Keep a
  restart policy and keep the journal directory across restarts.
- A name, a street address, or the last four digits of a card in free text
  is masked only by a rule (decision 176).
- With `[record] sample` below 1.0, a failure that occurs only once gives an
  incomplete capture, and the prefix holds only sampled operations
  (decision 175).
- Seeded replay knows only the rows the capture read. A fix that reads other
  rows sees them as missing. Redacted values are seeded as their digests, so
  logic that depends on a redacted value can give a different result.
- Seeded replay starts from the first recorded value of each row. A write
  from outside the app during the captured history (a manual update, another
  service) is not recorded, so the seeded state is wrong. Step 2 of "Proving
  a fix" (`still_fails` before the fix) catches it.
- Seeded replay of a race runs a bounded number of times. A rare
  interleaving can pass every run, so `fixed (seeded)` for a race is
  strong evidence, not proof.
- State older than the ring buffer is not recorded. Replay then reports
  `different_failure` or `diverged`, never a false `fixed`.
- Prefix operations that ran at the same time are replayed one after another.
  A bug that needs that overlap can report `different_failure`.
- A fix that adds a migration and queries a new column diverges, because no
  recorded rows have that column.
- A raw call that bypasses the hooks (a TypeScript library with its own socket
  code, or Rust code outside the lint) is not recorded. The result is
  `diverged` or a wrong compare. `reproit init` lists unhooked dependencies,
  unsupported library versions, and file reads that it detects (see
  "Adoption").
- Record mode costs more on Node.js versions before 26. At concurrency 8 the
  Express example adds about 10% p99 on Node.js 26, and far more on Node.js 22
  and 24 (decision 47). Node.js 22 and later are still supported.
- An out-of-memory crash from a slow leak over many operations does not
  reproduce from the prefix. The capture shows the memory growth, and replay
  reports `incomplete`.
- A crash is lost when the platform kills the whole container before memory
  pressure is detected, and the restart gets a new filesystem.
- Serverless functions (AWS Lambda, Vercel functions) are out of scope. They
  freeze or stop the process after the response, so the upload and the
  journal are not reliable.
- When the kernel kills the app for memory, the journal stays on its
  volume, and the next start uploads a sealed crash object that the CLI
  opens as an `unknown` crash (decision 176). A memory pressure capture
  needs growth that the 50 ms poll can see.
- A crash from outside the process (`docker kill` of the whole container)
  is reported as `unknown` at the next start, through a sealed crash object
  (decision 176). Replay then
  counts any crash as the same, and a target that waits on a timer that
  never fired in production stays waiting until the operation time limit.
- A signal sent with `kill` to a process that is PID 1 and has no handler
  is ignored by the kernel. A real fault still ends PID 1.
- The crash journal costs about 19 us (Axum) and 14 us (Express) of CPU per
  request in the examples (decision 81).
- An error log counts only from the app's own code. A library that logs an
  error it handles does not fail the operation (decisions 84 and 86).
- Express 4 is not supported: the error hook needs Express 5's router.
  `init --check` reports Express 4 as outside the tested versions
  (decision 141).
- When a Node.js library changes so that the SDK cannot patch it, every
  capture of the process is `incomplete`, not only the ones that call it
  (decision 143).
- `init` converts the calls that the ban list reports. It adds no job
  envelope, so a queue worker of a converted app runs outside any
  operation, and a call whose replacement has another signature is listed
  for a manual edit (decision 140).
- A Docker container on macOS cannot always reach a registry or sink on
  another LAN host. Use `host.docker.internal` for a service on the Mac.
- A crash with no operation in flight (an idle process, or a timer outside
  any operation) gives no capture. The next start uploads one capture for
  each crash group of the unfinished operations, and an idle process has
  none. The platform log
  still shows the exit code or signal.
- In JSON text, such as a cache value or a text body, a field rule applies
  by its last name at any depth, not by its path. So it can mask more than
  the path names. JSON text inside a string that is itself in JSON text
  (encoded twice) is not read. JSON text over 256 KiB or 64 levels deep,
  or not valid, is masked whole when it holds the quoted key of a rule. So
  replay of a call that carries it can diverge (decision 180).
- A hidden value in JSON text that the app does not get as a mask in
  replay, such as a constant, is masked in the capture. Replay matches it
  only in cache arguments and database parameters. In an outbound HTTP
  text body it gives `diverged` (decision 180).
- A Node.js app that holds a 17 to 19 digit card number as a JSON number
  writes other digits, because JavaScript changes the last digits above
  2^53. Those digits can stay in clear (decision 179).
- Replacing a known secret in JWT claims needs the journal. Without it,
  only the rule names apply (decision 155).
- A change in a redacted response field is not seen by compare when the
  capture's masks come from a key that replay does not have (decisions 158
  and 168).
- A random value inside a digest (a session ID in signed JWT claims, an
  HMAC input) or in an encoding other than hex or a UUID cannot be
  replaced by `keep`. When the verdict depends on it, keep refuses
  (decision 167). The login checks of both example apps refuse for this
  reason, and the committed example checks still hold the random values
  they were kept with.
- A capture made with no `REPROIT_REDACT_KEY` or with another key has no
  subject index, so `remove --subject` does not find it. Kept checks in
  git history are not erased (decision 168).
- A capture that does not open with `REPROIT_PRIVATE_KEY` (sealed to an
  old key) stops `bugs`, fail closed. Deleting a
  capture that names other subjects needs the private key. If the key is
  lost, only bucket tools delete it (decision 166).
- A check that `keep` ports (`--route`, `--set`, or `--answer`)
  is not shrunk. Run `reproit keep` on it again (decision 185).

## Cloud

Cloud is optional and is the paid product. The CLI and SDKs are free.

- Upload sink for captures.
- Grouping by error identity, priority, and assignment.
- A pull request bot that posts `check` results.

Replay does not run in Cloud. It runs in the user's CI and on developer
machines, so Cloud never holds user builds. Hosted replay in a microVM can come
later for teams without CI capacity.

## Implementation details

### Replay transport

- The CLI and the app talk over a Unix domain socket. A Unix socket works
  across a Linux network namespace, on macOS, and on Windows 10 1803 and later.
  TCP loopback does not cross a network namespace.
- The CLI passes `REPROIT_MODE=replay`, `REPROIT_REPLAY_SOCKET=<path>`,
  `REPROIT_APP_SOCKET=<path>`, and a one-time `REPROIT_REPLAY_TOKEN`.
- Frames are a 4-byte big-endian length, then canonical JSON. The maximum frame
  size is 1 MiB.

| Direction | Message |
|---|---|
| SDK to CLI | `hello {token, sdk, version}` |
| SDK to CLI | `effect {operation_id, seq, kind, call_key, call}` |
| CLI to SDK | `result {result}` or `diverged {reason}` |
| SDK to CLI | `outcome {operation_id, outcome}` |

### Inbound requests in replay

The app serves HTTP on `REPROIT_APP_SOCKET`, not on a TCP port. The CLI sends
each recorded request over that socket. There are no ports and no network.

- Rust: the app calls `reproit::serve(addr, router)` instead of `axum::serve`.
  It binds TCP in `record` mode and the Unix socket in `replay` mode.
  `axum::serve` is on the ban list.
- TypeScript: the SDK patches `server.listen` to use the socket in `replay`
  mode.

### Operation context

- Rust: a `tokio` task-local holds the current operation. The layer sets it,
  and `reproit::spawn` carries it into child tasks.
- TypeScript: `AsyncLocalStorage`.

### Call key

`call_key` is the SHA-256 of the canonical JSON of the kind and these fields:

| Kind | Fields |
|---|---|
| Database | SQL text with whitespace collapsed, parameter values |
| Http | Method, URL with sorted query, sorted headers without the denylist, body digest |
| Cache | Command and arguments |
| Crypto | Operation name, input digest, key digest |
| Env | Variable name |
| Clock, Random, Timer, Spawn | Kind only. Recorded order decides |

Redacted values enter the key as their digest.

### Sink

- One `Store` with four kinds: `s3` (SigV4 with the `aws-sigv4` crate, and
  the AWS credential order of decision 58), `gcs` (the JSON API with
  an OAuth token from Application Default Credentials), `azure` (the Blob REST
  API with a SAS token, account key, or managed identity), and `dir`. All use
  `reqwest`. Do not add a full cloud SDK for one call.
- Layout: `captures/<id>.json`, and `subjects/<subject>/<id>.json` for the
  subject index. The CLI still reads captures under `triaged/`, which the
  removed triage wrote.
- `bugs`, `fix`, `keep`, and `remove` read the sink, or `.reproit/captures/`
  when no sink is set.

### Cloud and login

The Cloud server lives in the private Cloud repository, so its API is designed
there. `login` and the Cloud sink adapter are built in a later goal, together
with that API. The rest of the product works without them.

### TypeScript build

`@reproit/sdk` uses `napi-rs` for the engine binding. Support Node.js 22 and
later.

## Code layout

The code follows the life of a capture. A reader who opens the files in flow
order reads the system in the order it runs:

```text
SDK hook -> engine buffer -> redact -> sample -> sink
  -> CLI bugs -> replay (serve, match, timers) -> compare -> minimize -> keep
```

```text
crates/
  record/            what a capture is
    capture.rs       Capture, label, revision
    operation.rs     Operation and its kinds
    effect.rs        Effect, call key
    outcome.rs       Outcome, error identity
    limits.rs        every limit in one place
    encode.rs        canonical encoding and validation
  engine/            what happens to a capture, in flow order
    sink/            mod.rs (Store), s3.rs, gcs.rs, azure.rs, http.rs,
                     upload.rs (queue, drain), upload/spool.rs
    buffer.rs        ring buffer of operations (record mode)
    journal.rs       crash journal
    journal/         reporter.rs (crash and memory pressure captures),
                     frame.rs, seal.rs, sealed_crash.rs
    memory.rs        journal mapping, peak memory, cgroup v2 files, and
                     `memory::watch` for pressure
    disk.rs          disk full: stop writing, retry on the `watch_disk` thread
    redact.rs
    sample.rs        failures, and successes by new path
    serve.rs         replay socket for the SDK
    matcher.rs       find the recorded result for a call
    timers.rs        virtual timers
    compare.rs
    diff.rs          root cause from stored captures, for `fix`
    minimize.rs
  cli/
    commands/        one file per command: init, bugs, fix, keep, check,
                     remove, mcp. Helpers: port.rs (the port flags
                     of keep), retention.rs (bucket lifecycle rule),
                     coverage.rs (the check of init), minimize.rs
    app.rs           build and start the user app
    sandbox/         linux.rs, macos.rs, windows.rs
    sink.rs          read captures from Cloud or object storage
    crash.rs         portable crash kinds of a replayed app's exit
    config.rs        reproit.toml
  sdk/               the Rust SDK
    mode.rs          Record, Replay, Off: chosen once at startup
    layer.rs         tower layer for inbound requests
    hooks/           http, sqlx, redis, time, rand, env, crypto, task,
                     log (error logs as failures)
sdk-ts/
  src/
    register.ts      the one import
    engine.ts        N-API binding
    middleware/      express.ts, fastify.ts
    hooks/           same names as the Rust hooks
examples/
  todo-axum/         reference scenario, also the acceptance tests
  todo-express/
  quickstart/        the README quickstart: one route, one planted bug
```

Rules:

- Each crate's `lib.rs` starts with a short flow description and declares its
  modules in flow order.
- One concept per file. No `utils` or `common` modules.
- Every hook has the same shape: one function per call with the record path
  and the replay path side by side, so both modes are read together.
- Rust and TypeScript hooks use the same file names, so a reader can compare
  them.
- The acceptance tests in `examples/` walk the full flow, from a request to a
  kept check. They are the first thing a new reader should run.
- Files stay at 1,000 lines or fewer, and functions aim for 70 lines or
  fewer.

## Build order

1. `reproit-record`, `reproit.toml`, and the reference scenario as the
   acceptance case for Axum and Express.
2. Rust failure path: `tower` layer, `sqlx`, clock, randomness, env. Then
   capture, local store, `check`, compare.
3. The rest of the Rust hooks: `hyper` connector, Redis, timers, crypto, tasks,
   and the `clippy.toml` ban list.
4. Success capture, sampling, ignore rules, and `keep` for changed successes.
5. Prefix replay, child operations, and the minimizer.
6. Replay isolation on Linux, macOS, and Windows. Debugging and perturbation.
7. Redaction, the upload sink, assertions, and `stale` with `port`.
8. The TypeScript SDK on the same engine.
9. The Cloud adapter and `login`, in a later goal with the Cloud API.
10. Capture in any deployment: the journal, `reproit run`, the spool,
    shutdown drain, the `s3`, `gcs`, `azure`, and `dir` sinks with their
    platform credentials, and replay of crashes.
11. Finding bugs: error logs as failures, success upload by new path, the
    finished-operation ring with `want`, retention with `prune`, and `diff`.
12. Trial fixes, then seeded replay. First: the Node.js prefix replay bug
    ("the app closed the replay connection" on longer histories, with a
    regression test), the revision fail-open rule, and "Packaging". Then
    column origins in the SDKs, and seeded replay in `check`. Also the
    journal privacy rules and `journal_mib` in "Journal".
13. Adoption, as specified in "Adoption".
14. Simple product and readability (decision 190). In this order:
    1. The six commands and the automatic parts in "Simple product". Remove
       `want`, `prune`, `diff`, `debug`, `list`, `triage`, `minimize`, and
       `port` as commands, with their code where nothing else uses it.
    2. The contract in "Driver adapters", with `pg`, `sqlx`, `redis`, and
       `ioredis` moved onto it.
    3. The trial 14 leaks and false results: card forms with `+`, `%20`, a
       tab, or `%3D`, and the `$.name` rule on Postgres error fields. The
       other trial 14 findings stay in the backlog.
    4. The readability pass: split each file over 1,000 lines, remove
       duplicates, and keep one implementation of each rule. Every test of
       a kept behavior passes with no change to its assertions.
    5. A README of at most 300 lines that shows the six commands. Limits go
       in one section.
    6. Then one adoption trial with a fresh agent, as a check and not a
       loop. Its findings go to the backlog, except a blocker by decision
       188.
15. Driver adapters for `mysql2`, `mongodb`, and `sqlx` MySQL, as specified
    in "Driver adapters".

Done when:

- The reference scenario passes locally with no network, database, or
  secrets, for Axum and Express, on macOS, Linux, and Windows.
- A failing capture shrinks and still reproduces.
- A changed success is reported until it is kept.
- No redacted field appears in a stored or uploaded capture.
- An SDK fault in `record` mode never changes an app response.
- A request that panics, segfaults, gets `SIGKILL`, or runs out of memory
  gives a capture that replays as `still_fails`, in a container with a
  memory limit. The journal is on a volume that the restart keeps, and the
  next start uploads the capture (decision 193).
- A request the app catches and logs as an error gives a failure capture.
- A wrong result with no error gives a capture through a soft assertion.
- `reproit fix` names the field that separates the failures from the
  successes.
- A new user goes from install to a passing CI check with only `init`,
  `fix`, `keep`, and `check`, and no wrapper in the deploy.
- A new driver adapter needs no edit outside its own file, its `system`
  value, and its compat matrix entry.
- A race fixed with an atomic update and a stale cache fixed with an
  invalidation each go from `still_fails (seeded)` to `fixed (seeded)`.
- A new user installs and integrates from the README alone, with no source
  reading.
- No secret or redacted field appears in the journal or the spool on disk.
- `reproit init` makes an existing Axum app record correctly with no manual
  code edits, and the clippy ban list then reports no bypass.
- An independent adoption trial (a team lead deciding whether to adopt) ends
  with no blocker.
- A new user reaches a capture in MinIO, `check`, `keep`, and a passing CI
  run from the README alone, in a slim container image with no CA package.
- A full disk never stops or slows the app.
- Source size stays under a hard ceiling, tests excluded: `reproit-record`,
  `reproit-engine`, and the CLI at most 21,000 lines together, by the count
  of decision 192 (decision 193). A later feature fits under the ceiling or
  removes code. The ceiling is not raised. History: 8,000 through step 9,
  9,000 after step 10, 10,100 after step 11 (decision 87), 11,500 after
  step 12, 21,559 at the end of step 13 and 20,641 after the step 14
  readability pass (decision 192). Each SDK at most 4,000 lines.

## Backlog

- Cut the Node.js journal encoding (decision 81): a compact binary record
  form, or native per-call bookkeeping, measured as CPU per request.
- Move the per-call bookkeeping of the Node.js record path into native code,
  and measure it against the decision 47 baseline (Express +10.2% p99, about
  500 us, at concurrency 8 on Node.js 26). Include the journal redaction
  calls (decision 120): fewer native calls per request, with the masking
  still in the engine (decision 111).
- Replay across platforms (decision 128): a SigV4-signed call recorded on
  macOS does not match on Linux, because the SDK signs a user agent that
  names the OS. Match such calls without the signature, or record the
  platform and say that the check needs it.
- Support Express 4: its router has no `router` package, so the error hook
  does not attach (decision 141).
- Test that `axios`, `node-fetch`, and `got` go through the hooked `http`
  module, and then move them from the unhooked I/O list in `compat.json`
  to the hooked list.
- Run `.github/workflows/compat.yml` on GitHub. Every entry passed locally
  with the same runner, but the workflow itself has not run.
- Capture the body when the Express middleware comes after a body parser,
  from the parsed `req.body`, so an app that has it in the wrong place
  still replays (decision 142).

## Decisions log

Gaps and errors found during the clean-room rewrite, and the decision taken
for each.

1. **Outcome stores headers and body.** The record format lists only
   `status, body_digest, error`. `[compare] ignore` needs the JSON body and the
   headers, so `Outcome` also stores `headers` and `body`. `body_digest` stays.
2. **`Capture` has `children`, `replayability`, `captured_at_ms`, and
   `ported`.** Child operations need a place in the capture.
   `replayability` holds `incomplete` and `unsupported` with a reason.
   `ported` holds the translation that `reproit port` stores.
3. **`ErrorIdentity` has a `message`.** It is shown to the developer but is
   not part of the identity, because messages often hold changing values.
4. **Typed calls.** `Effect.call` is a typed enum per kind. A database
   connection is `Database { sql: "CONNECT" }`. The `host` header is not in
   the HTTP call key, because the URL already holds the host.
5. **`reproit.toml` parser is in `reproit-record` (`config.rs`), not in
   `cli/config.rs`.** The SDKs read `[redact]` and `[sink]` too, and there
   must be one parser. `[sink]` adds `endpoint` and `region` for
   S3-compatible stores such as MinIO.
6. **`Verdict` is in `reproit-record`.** `[check] block` in the config
   names verdicts, so the type lives next to the config.
7. **A `body.rs` module in `reproit-record`.** Bodies appear in inputs,
   outcomes, and HTTP effects. JSON bodies are parsed so redaction and ignore
   rules can address fields. JSON digests use canonical form.
8. **Success budget.** The design gives no value. It is 2 captures per route
   and status per 60 seconds (`limits::SUCCESS_BUDGET`).
9. **Redaction masks keep their shape.** A redacted value becomes
   `redacted-<32 hex>`, an email becomes `redacted-<hex>@redacted.invalid`, and a
   URL becomes `<scheme>://redacted-<hex>.invalid`. The mask is an HMAC with a
   random key per process, so emails cannot be found by guessing. Replay never
   needs the key: the app receives masks and makes the same masked calls. The
   shape keeps the app's input validation working in replay.
10. **Scope of redaction.** Secrets from credential headers and `[redact]`
    fields are replaced everywhere in the capture. Environment values are
    replaced only inside dependency calls and results, because a short value
    (a bucket name) can also be a word in a request path. Values shorter than
    4 characters are only masked where they are found, never searched for in
    other text. Clock and random results are never changed, because a changed
    random value breaks the replayed app.
11. **Crypto inputs.** A crypto call stores the SHA-256 of its input and key.
    Redaction maps the digest of each secret to its mask, and in replay a
    masked input is used as its own digest. So the same call key appears in
    both modes without the real secret.
12. **Upload code is in the engine (`sink.rs`).** The SDKs upload and the CLI
    reads, through one S3 implementation. `cli/sink.rs` only opens the store
    from the config.
13. **Example backing services.** MinIO and Mailpit are reached by name
    through the shared edge proxy. Postgres and Redis use a loopback port that
    Docker chooses, because the apps run on the host in record mode.
14. **One replay socket, no app socket.** The design has the app serve HTTP
    on `REPROIT_APP_SOCKET`. Node.js cannot listen on a Unix socket on
    Windows (it uses named pipes), and tokio has no Unix sockets on Windows.
    So the SDK connects to the CLI socket twice: an effects channel and a
    control channel. The CLI sends `run {operation}` on the control channel,
    and the SDK dispatches the recorded request to the app in-process (Rust:
    `Router::oneshot`, Node.js: an in-memory socket pair). The app opens no
    socket at all in replay. `REPROIT_APP_SOCKET` is not used.
15. **`stale` needs to know that no handler took the input.** A 404 from a
    handler is an ordinary outcome (a fix can return it). The outcome message
    carries `handled`: false when no route matched (Rust: no `MatchedPath`,
    Node.js: no `req.route`) or no job handler is registered. `stale` is a
    404 or 405 with `handled = false`, or a 400 or 422 for a success capture
    that was recorded with a 2xx or 3xx status. A divergence stays
    `diverged`: the CLI cannot tell which calls a rework changed.
16. **Compare skips transport headers.** `date`, `connection`, `keep-alive`,
    `transfer-encoding`, and `content-length` are not compared. Axum adds
    `content-length` outside the route layers, so record mode never sees it.
    The body is compared anyway. Credential headers are not compared either.
17. **Calls outside an operation.** After startup, a call outside any
    operation (a queue poll loop) is not recorded. In replay the clock,
    randomness, and timers use the real source there, and I/O fails with
    `diverged`. `reproit::job::spawn_worker` does not run the loop in replay.
18. **Jobs carry an envelope.** `reproit::job::envelope` wraps the payload as
    `{job, id, parent, payload}` in the enqueuing operation, so the job
    knows its parent and gets an ID replay can derive. Other consumers of
    the queue see the envelope.
19. **Rust hook APIs.** A `hyper` connector sees TLS bytes, so outbound HTTP is
    hooked at the request level: `reproit::http::Client` wraps
    `reqwest::Client`. This covers S3 with `SigV4` header signing, because
    `authorization` is not in the call key and the signing time comes from
    the replayed clock. The AWS SDK and SeaORM are not covered yet.
    `sqlx` rows cannot be built without a connection, so
    `reproit::sqlx::query` returns rows as JSON that the app decodes with
    `serde`, in every mode. Redis replies are JSON the same way.
    `reproit::crypto` covers JWT sign and verify and argon2 hash and verify.
20. **Linux sandbox is a seccomp filter, not namespaces.** Ubuntu 24.04 (the
    DGX host) blocks unprivileged user namespaces through AppArmor, so a
    namespace sandbox cannot start without root. A seccomp filter needs no
    privileges: every `socket` call except `AF_UNIX`, and `io_uring_setup`,
    fails with `EACCES`. The CLI applies it in a helper process
    (`reproit __sandbox`) that then runs the app.
21. **Reference scenario: fixes add no dependency call.** A fix that makes a
    new call can only be `diverged` (a known limit). So Bug A reads the
    object before it uses the content type, and Bug B reads the flags with
    one query and counts in the app.
22. **A task is never a capture target.** A spawned task runs inside its
    parent in replay, and the CLI cannot start it alone. A task stays in the
    ring buffer and is stored as a child of its parent. A failure in a task
    is seen through its parent.
23. **`reproit init` limits the ban list to the app's dependencies.** Clippy
    rejects a `disallowed-methods` path that it cannot resolve, so init
    writes only the entries for crates in `Cargo.toml` (and `std`).
24. **macOS uses the sandbox helper too.** `sandbox-exec` is a system binary
    that lldb may not attach to, so `reproit debug` could not debug through
    it. The helper (`reproit __sandbox`) applies the same profile with
    `sandbox_init` and then runs the app. All three hosts now share the
    helper design, and the debugger starts the helper and follows the exec
    into the app.
25. **Windows AppContainer needs the session's window station and desktop.**
    In a session without a console user (SSH, CI services) every process in
    the AppContainer fails with `STATUS_DLL_INIT_FAILED`. The helper grants the
    container SID access to the window station and the desktop of the
    session, to the replay directory, the project, and the program's
    directory. It runs the app in a job object that kills it when the helper
    ends.
26. **Debugging.** `reproit debug` uses `lldb` (macOS), `gdb` (Linux), or
    `cdb` (Windows), or `REPROIT_DEBUGGER`. A Node.js app gets
    `--inspect=127.0.0.1:9229` and runs without the network sandbox, because
    the inspector needs a TCP port; the result is labeled `unsandboxed`.
    `--rr` runs `rr record` inside the sandbox, so the trace starts at the app
    and `rr replay` has its symbols. rr 5.10 does not support the DGX CPU
    (Arm part `0xd87`), so `--rr` is verified on the x86_64 Linux host.
    `--set` takes the stored result JSON, `{"ok": ...}` or `{"error": ...}`.
27. **`keep` scan allows reserved domains.** An email at a domain reserved for
    examples and tests (RFC 2606 and RFC 6761: `.test`, `.example`,
    `.invalid`, `.localhost`, `example.com`, `.net`, `.org`) cannot belong to a
    person, so the scan accepts it. Masks are accepted too. Every other
    email, JWT, bearer token, AWS key ID, private key, common API token, or
    URL password is refused.
28. **`port` inputs.** `--route /old=/new` renames a path prefix in every
    recorded request, `--set <pointer>=<json>` changes one value, and
    `--file` takes a whole edited capture. Call keys are recomputed. The port
    is kept only when replay is not `stale` or `diverged`, and `ported`
    stores each changed JSON pointer with its old and new value.
29. **S3 sink credentials** come from `AWS_ACCESS_KEY_ID`,
    `AWS_SECRET_ACCESS_KEY`, and the optional `AWS_SESSION_TOKEN`. The engine
    reads them directly, so they never enter a capture. The S3 client is
    made on first use, in the uploader thread.
30. **The fault switch.** `REPROIT_FAULT=begin|effect|end|sink` makes the
    engine panic at that point in record mode. The acceptance test uses it
    to show that an SDK fault never changes an app response.
31. **Acceptance test.** `examples/acceptance.sh <app>` walks the whole flow
    for one example. Each example has an `acceptance-app.sh` with its build,
    start, and the source edits for the fixes and API changes. The kept
    checks it leaves in `examples/<app>/reproit/kept/` are replayed on the
    other hosts.
32. **TypeScript layout.** `sdk-ts/native` is the napi-rs crate that exposes
    the engine. `src/mode.ts` mirrors Rust's `mode.rs`, and `src/serve.ts`
    holds the replay dispatcher (Rust has it in `layer.rs`). The database
    hook is `pg.ts`, named after its driver like Rust's `sqlx.rs`; the other
    hook files share the Rust names.
33. **TypeScript scope of the first release.** Hooks: `fetch`, `http`, and
    `https` (which cover `undici` through `fetch` and the AWS SDK), `pg`,
    `redis`, `ioredis`, `jsonwebtoken`, `argon2`, and `bcrypt`. Middleware:
    Express and Fastify. Not yet: `mysql2`, `mongodb`, `jose`, Hono, and Next.js
    API routes. `reproit init` lists such dependencies as unhooked.
34. **Driver work is suppressed.** A pool opens connections inside whichever
    request runs first, and a handshake draws random bytes (SCRAM in `pg`, the
    client ID in `node-redis`). These calls are not the app's doing, so
    connection work runs suppressed: its hooked calls are live and
    unrecorded in both modes. Callbacks are bound to the caller's context,
    so the app's own continuation is recorded again. In replay, connect
    does nothing.
35. **Missing timers and env reads do not diverge.** A timer is recorded
    when it fires, so a timer with no recording was cleared and never fires
    in replay. Runtimes and libraries read the environment depending on the
    terminal (Node.js reads `FORCE_COLOR` when it prints), so an env read
    with no recording answers "not present". Neither is I/O, and the replay
    environment holds no secret: the CLI starts the app with only `PATH`,
    `HOME`, temp, locale, and Windows system variables.
36. **Env values a library branches on.** A mask changes what a library
    does with a value: the AWS SDK sends a `LocationConstraint` body for any
    region but `us-east-1`. `[redact] keep_env` lists variables with no
    secret that are stored and replayed as they are. `NODE_ENV`, `TZ`, and
    `RUST_LOG` are always kept.
37. **A thrown error that becomes a 4xx is not a failure.** Express apps
    throw errors for 404 responses. A thrown error fails the operation only
    when the response is a 5xx. An assertion always does. The identity uses
    the route template known at the end of the request.
38. **Compare skips `etag`.** Express derives it from the response body, and
    in record mode the body still holds the unredacted values. The body
    itself is compared.
39. **Record-mode cost.** The engine computes call keys and checks the frame
    limit only for operations it captures, and it estimates the ring buffer
    size without encoding each operation.
40. **`user-agent` is not in the HTTP call key.** The AWS SDK puts the OS and
    the Node.js version in it, so a capture from macOS would never match a
    replay on Linux. Like `host`, it does not describe the request.
41. **Node.js records one operation per crossing.** Each call into the
    addon costs a crossing and JSON work on both sides. The TypeScript SDK
    collects an operation's effects in JavaScript and hands the finished
    operation, with raw bodies, to the engine in one call. A background
    thread records it in completion order through a bounded queue of 4,096
    operations; a full queue drops the operation. So `REPROIT_FAULT=begin`
    and `effect` apply only to the Rust SDK. The Rust record path also
    leaves the response digest to capture time.
42. **Overhead benchmark method.** `examples/bench.sh` runs the release build
    in `off` and `record` mode in alternating rounds, with 4,000 requests at
    concurrency 8 per round (a mix of list, stats, and update requests by a
    logged-in user, against live services and the S3 sink), and compares the
    median p99. The Node.js addon must be a release build.
43. **Node.js in the Windows AppContainer.** The helper looks a bare program
    name up on `PATH` and grants its directory, because a user-wide install
    (WinGet puts Node.js under `AppData`) is not readable by the container.
    It starts Node.js with `--preserve-symlinks --preserve-symlinks-main`,
    because Node.js otherwise calls `lstat` on every parent of the entry
    script, and the container may not read `C:\`. The SDK must live inside
    the project (`node_modules`), as a registry install puts it.
44. **The TypeScript SDK reads the revision only in record mode.** It uses
    `REPROIT_REVISION`, then `.reproit-revision`, then `git rev-parse HEAD`
    with a 5-second limit. In replay, git may not run inside the sandbox.
45. **The overhead target is met for Rust, not for Node.js at high load.**
    Measured on an M1 Ultra against live services, release builds, 7
    alternating rounds, median p99, closed-loop at concurrency 8 (the Node.js
    event loop about 65% busy in off mode):
    - Axum: +1.9% (also +2.8% open-loop at 2,000 req/s).
    - Express: +6% and +12.7% in two runs, then +3.8%, +27.3%, +5.7%, and
      +8.2% on the committed code. One run in six meets the target. Record-mode p99 is steady at about
      5.0 to 5.3 ms; off-mode p99 swings from 4.4 to 5.7 ms between rounds.
    At concurrency 4 both apps measure below zero (Express -7.9%, Axum
    -2.6%): the benchmark cannot resolve a few percent at that load, so that
    is not a pass. Record mode costs Express about 25 to 45 us of event-loop
    CPU per request (80 at first). At 65% load a 5% p99 budget allows about
    2 to 3% extra CPU, under 10 us per request, which the JavaScript hooks do
    not reach: each request still pays for an async context, its body
    capture, and its hooked calls. `examples/bench.sh` takes a fifth argument,
    a request rate, for an open-loop measure.
    Later measures on the same code: an off-against-off control run moves
    by about 3% (+3.0%, -2.3%, +1.4%), so Express's real added p99 at
    concurrency 8 is about 7 to 9%. With every library hook removed, the
    middleware and ring alone add about 5%. Removing the ring, or building
    header pairs and bodies only on capture, gave no change outside that
    noise. At concurrency 1 (no queueing) record mode adds +3.0% for Express
    and -1.9% for Axum. The design does not fix the load for the target, and
    decision 42 chose concurrency 8. Changing that choice after these
    results is the owner's decision, so it stays at concurrency 8 and the
    Express result there is a fail.
46. **The Node.js SDK keeps the ring of recent operations itself.** Encoding
    each finished operation for the engine cost more event-loop time than the
    request's own hooks. So `src/buffer.ts` keeps finished operations as
    JavaScript objects, in a ring with the engine's limits (`limits()`). For
    each operation it asks the engine `should_capture` (the engine's sampler
    and rate limits still decide). Only for a captured operation does it
    encode the startup operation, the ring, and the target, one operation per
    event-loop turn so no request stalls behind it, and hand them to the
    engine, which assembles, redacts, and uploads the capture as before.
    Database rows are encoded only then: a row the app changes after the
    query, before the capture, is stored as changed.
47. **Overhead targets, and Express as a known gap.** Rust at most 5% p99,
    Node.js at most 10% p99, both at concurrency 8. The gate is the median
    p99 of each mode over 10 interleaved off and record rounds per app
    (`examples/bench.sh` default), and it also prints the added
    microseconds so users can compare them with their own request times.
    Reason for a separate Node.js target: decisions 45 and 46 show that the
    Node.js record path cannot reach 5% at this load. The middleware and ring
    alone add about 5%, and the rest is spread over every hooked call, with
    no single large cost left. An off-against-off control run moves by about
    3%.
    **Known gap:** Express does not meet 10% reliably. On Node.js 26.8.1
    (M1 Ultra, release builds) ten 7-round runs gave a median of +10.2%,
    about 500 us on an off-mode p99 of about 5 ms. Two 10-round gate runs
    gave -1.8% and +10.4% (517 us), with other apps loading the machine.
    Older Node.js versions cost more: Node.js 22.20.0 +13.5% (668 us, one
    10-round run), Node.js 24.11.1 +30 to +35% (three 7-round runs).
    `package.json` still accepts Node.js 22 and later (see Known limits).
    Both concurrency figures:
    - Concurrency 8 (event loop about 65% busy): Express about +10% (about
      500 us), Axum +0.3 to +4.2% (14 to 225 us), with one +8.5% run on a
      loaded machine.
    - Concurrency 1 (no queueing): Express +3.0% (about 170 us), Axum -1.9%
      (no measurable cost).
    The backlog has the follow-up: native per-call bookkeeping, measured
    against this baseline.
48. **Journal file format.** One file per process,
    `<journal dir>/<start ms>-<pid>-<random>.journal`, of exactly 8 MiB
    (`JOURNAL_BYTES`), mode 0600 in a 0700 directory. It has a 4 KiB header
    (magic, state, active ring half, lossy flag, and the process metadata:
    revision, runtime, SDK version, pid, start time, and the cgroup memory
    limit), a 1 MiB startup area, and two ring halves of about 3.5 MiB. The
    startup operation is written to its own area, so the ring never
    overwrites it. When the active half is full, the other half starts again,
    and a reader reads the older half, then the active half. So the prefix
    holds at least one full half of recent operations. A record is a 4-byte
    length and then JSON. The writer writes the JSON, then a zero length after
    it, then the length, so a reader never sees a partial record. A record
    that does not fit sets the lossy flag, and every capture from that
    journal is `incomplete`.
49. **A lock tells a live journal from an ended one.** The process holds an
    exclusive file lock (`File::try_lock`) on its journal while it runs. A
    reader that can lock a journal knows that its process ended. It reads the
    journal and deletes it while it holds the lock, so two readers never
    report the same crash. A scan reads at most 64 journals.
50. **The journal holds unredacted data.** (Replaced in step 12 by decision 109: the journal and the spool hold only redacted data.) Redaction replaces a secret in
    every part of a capture, so it needs the whole capture. The journal is
    like the process memory: private to the user, never uploaded, and deleted
    after it is read. Each capture made from it is redacted before it is
    uploaded or spooled.
51. **What the journal keeps.** Records are `begin` (name, parent, input),
    `input` (a body or route known later), `effect`, `incomplete`, `end`
    (status and error identity only), and `fatal` (the error identity of a
    panic or uncaught exception). So the earlier operations of a crash
    capture have no response headers or body. Compare uses only the target.
    The Node.js SDK journals an HTTP request when it arrives, and again with
    its body when the body is read. Express knows the route template only at
    the end of a request, so a Node.js crash capture names the raw path.
52. **The Node.js SDK journals with one addon call per record.** Each hook
    sends its record as a JSON string to `journalWrite`. A database result
    that the SDK encodes only for a capture (decision 46) is encoded at once
    for the journal, because a crash can come before the capture.
53. **Crash captures.** `Capture` has an optional `crash`: the source
    (`crashed` or `memory_pressure`), the kind (`signal` with a portable name,
    `exit_code`, `out_of_memory`, or `unknown`), the cgroup memory limit, and
    the peak memory seen. The target outcome is status 500 with the error
    identity `crashed:<kind>` (for example `crashed:SIGSEGV`) or
    `memory_pressure`, and the route. A fatal record adds its frame and
    message. When a fatal record names an unfinished operation, only that
    operation is captured: the others were stopped by it. A journal gives at
    most 16 captures (`UPLOAD_CAPTURES`). A crash during startup gives no
    capture, because replay needs the finished startup operation.
54. **Crash kind without the supervisor is `unknown`.** The SDK reads the
    journals of ended processes at its next start and cannot see how they
    ended. Replay counts any abnormal end of the target as the same crash,
    and a peak memory at or above the recorded limit too.
55. **A `SIGKILL` that is not an out-of-memory kill is `incomplete`.** The
    supervisor sees the cgroup `oom_kill` count. A `SIGKILL` without it came
    from outside the process, and replay cannot reproduce it, so the capture
    is `incomplete` and never gives a false `fixed`.
56. **Crash replay.** The CLI maps the exit status of the replayed app to the
    same portable kinds: Unix signal names, and Windows NTSTATUS codes with
    the same meaning (access violation to `SIGSEGV`, fast fail and abort to
    `SIGABRT`). The Windows sandbox helper now exits with the full 32-bit
    status of the app. The SDK reports the peak memory of its process with
    each replayed outcome (`getrusage` on Unix, `GetProcessMemoryInfo` on
    Windows), in both SDKs through the engine. The verdict of a crash
    capture is `still_fails` when the app ends the same way during the
    target, or when an out-of-memory or unknown crash reaches the recorded
    limit. It is `fixed` when the target completes without a failure, and
    `different_failure` otherwise. A kept fixed crash compares as before.
57. **Crash routes in the examples.** The examples have test-only routes
    under `/crash/` when `EXAMPLE_CRASH_ROUTES` is set. The Rust fatal panic
    is a panic inside an `extern "C"` function, which cannot unwind and so
    aborts, as with `panic = "abort"`. The Rust build script takes
    `REPROIT_REVISION` from the environment before it asks git, so a
    container build without `.git` has a revision. `reproit init` writes the
    same build script.
58. **A short hand-written AWS credential chain, not `aws-config`.**
    `aws-config` is async. It needs a tokio runtime in the uploader thread
    and brings about 40 crates into the CLI and the Node.js addon. The chain
    is five file or HTTP reads on the blocking `reqwest` client that the sink
    already uses, in the AWS SDK order: environment, shared credentials file,
    web identity (STS `AssumeRoleWithWebIdentity`), the ECS container
    endpoint (also the EKS Pod Identity token file), then EC2 IMDSv2
    (`AWS_EC2_METADATA_SERVICE_ENDPOINT` replaces its host,
    `AWS_EC2_METADATA_DISABLED=true` skips it). The shared file comes before
    IMDS, so a laptop does not wait for the IMDS timeout. Only static keys
    are read from the shared file: SSO and role chaining are not supported.
    Credentials that expire are fetched again 5 minutes before they expire.
59. **One remote store for the cloud sinks.** `RemoteStore` does the status
    checks, the missing-object case, the object prefix, list paging with its
    page limit, and the error text once. `s3`, `gcs`, and `azure` only build
    their requests and parse one list page. All remote
    kinds share one client: a 3 s connect timeout, a 30 s request timeout, a
    5 s timeout for metadata servers, no redirects, 8 MiB per object or list
    page, and 64 KiB per credential response. A request error never holds
    the URL, which can hold a SAS token.
60. **Sink URLs.** `s3://bucket/prefix`, `gs://bucket/prefix`,
    `azure://account/container/prefix`, and for `dir` a path or
    `dir:///absolute/path`. A relative `dir` path is relative to the project
    root. Name and prefix parts allow only letters, digits, `-`, `_`, and
    `.`. `endpoint` is the account URL for Azure and the API root for GCS.
61. **Emulators and GCS and Azure credentials.** As in the Google client
    libraries, `STORAGE_EMULATOR_HOST` makes the `gcs` sink use that host
    with no token. Azurite uses its public development key through
    `AZURE_STORAGE_KEY`, so the tests check real SharedKey signing. A GCS
    service account key file is signed as an RS256 JWT with `aws-lc-rs`,
    which rustls already builds. `GCE_METADATA_HOST` replaces the metadata
    host. The `authorized_user` file of `gcloud auth application-default
    login` is not read. Azure order: `AZURE_STORAGE_SAS_TOKEN`, then
    `AZURE_STORAGE_KEY`, then a managed identity from `IDENTITY_ENDPOINT`
    with `IDENTITY_HEADER` (Container Apps) or from IMDS
    (`AZURE_POD_IDENTITY_AUTHORITY_HOST` replaces its host).
    `AZURE_CLIENT_ID` selects a user-assigned identity. Credentials are
    resolved at the first request, so a missing credential is an upload or
    list error, not an error when the store opens.
62. **Spool layout and sharing.** The spool is `<journal dir>/spool/`. Each
    file is `<ms>-<pid>-<seq>.capture` and holds the store key, a newline,
    and the redacted capture. A write goes to a temporary file and then a
    rename. A process claims a file by renaming it to `.claim`. A claim or
    temporary file older than 10 minutes belongs to a process that ended and
    is taken back. An upload after a lost claim writes the same key again,
    which does no harm. The 64 MiB bound covers the whole spool directory,
    so processes that share a journal directory share one bound. The oldest
    pending capture is deleted first. Claimed files count but are never
    deleted.
63. **Spool retry.** The uploader thread retries the spool at its start,
    after each successful upload, and every 30 s while the sink fails. It
    uploads queued captures first.
64. **Drain.** A drain sends new captures to the spool directly. Queued and
    in-flight uploads continue until the queue is empty or 5 s pass. Then
    the rest of the queue and the in-flight capture go to the spool.
65. **Rust shutdown.** `reproit::serve` stops gracefully on `SIGTERM` or
    Ctrl-C in every mode, drains, marks the journal clean, and returns. The
    off mode does the same, so record mode does not change behavior.
    `serve_with_shutdown` drains after the app's own signal, and
    `reproit::shutdown()` is for apps that end another way. In safe Rust the
    process cannot raise `SIGTERM` again after tokio handles it, so it exits
    with code 0 after a clean shutdown.
66. **Node.js shutdown.** In record mode the SDK adds one `SIGTERM`
    listener. When it is the only one, it drains on a worker thread, marks
    the journal clean, removes itself, and raises `SIGTERM` again, so the
    process still ends by `SIGTERM`. A second `SIGTERM` ends the process at
    once. When the app has its own listener, the SDK does nothing on
    `SIGTERM`. On `exit` it writes the queued captures to the spool with no
    network, and an exit with code 0 marks the journal clean. A capture that
    the event loop is still encoding when the process ends is lost.
67. **`reproit run` exit code.** The supervisor exits with the exit code of
    the child. When signal N kills the child on Unix, the supervisor exits
    with 128 + N, as shells do. It never raises the signal on itself, so it
    never dumps core. On Windows the full 32-bit exit code passes through. A
    program that is not found gives 127, and one that cannot start gives 126.
68. **Signals on Unix.** The supervisor blocks `TERM`, `INT`, `HUP`, `QUIT`,
    `USR1`, `USR2`, `WINCH`, `ALRM`, and `CONT` in every thread, and one
    thread takes them with `sigwait` and sends them to the child. The child
    starts with them unblocked again (macOS keeps the mask over `exec`). It
    does not forward fault signals, `KILL`, or the stop signals. It sees the
    end of the child with `waitid(WNOWAIT)` and stops forwarding before it
    reaps the child, so no signal reaches a reused PID. As PID 1 on Linux it
    also reaps orphans, as tini does. The child stays in the supervisor's
    process group, so in a terminal Ctrl-C can reach the child twice.
    Containers and systemd have no terminal.
69. **Windows stop path.** The child shares the console, so Ctrl-C,
    Ctrl-Break, close, and shutdown reach it directly, and the child decides.
    The supervisor uses a console handler, not the ignore flag, which the
    child would inherit. For close, logoff, and shutdown the handler waits
    for the child, within the Windows time limit. The child is in a job
    object that ends it when the supervisor ends.
70. **One map of crash kinds.** `cli/crash.rs` maps an exit to a portable
    kind for `reproit run` and for replay. Windows codes: `0xC0000005` and
    `0xC00000FD` to `SIGSEGV`, `0xC0000006` to `SIGBUS`, `0xC000001D` and
    `0xC0000096` to `SIGILL`, `0xC000008C` to `0xC0000095` to `SIGFPE`,
    `0xC0000409`, `0xC0000602`, and exit code 3 to `SIGABRT`, `0xC000013A`
    to `SIGINT`, and `0xC0000017` to out of memory. A program that exits
    with 3 on purpose is reported as `SIGABRT`.
71. **Out of memory in the supervisor.** The kind is `out_of_memory` when
    the `oom_kill` count in `memory.events` went up while the child ran. The
    limit is `memory.max`, and the peak is `memory.peak`, or the highest
    polled `memory.current` on kernels without `memory.peak`. The cgroup
    directory comes from `/proc/self/cgroup` and the cgroup2 mount in
    `/proc/self/mountinfo` (`memory::Cgroup`, one reader for the SDK and the
    supervisor). A limit of `max` turns polling off.
72. **Pressure polling.** The supervisor reads `memory.current` every 50 ms
    and reports once per episode, at 90% of the limit or more. The next
    episode starts only after use falls below 90%. Each read costs about
    150 us of kernel time on a 20-core host, so 50 ms costs about 0.35% of
    one core (25 ms costs about 0.6%). An operation reported for pressure is
    not reported again when the process then crashes.
73. **The supervisor never harms the child.** Every reporter call runs inside
    `catch_unwind`. After a failure the reporter is dropped with one warning.
    The supervisor calls `finish` with the 5 s drain on every exit, also on
    exit 0, so pressure captures can upload.
74. **Size budget counts physical lines.** The budget in "Build order"
    counts every line of each `src` file before its `#[cfg(test)]` module,
    with blank and comment lines. Step 10 first came to about 10,250 lines,
    so the code was made shorter to fit: one remote store for the three
    cloud sinks, shared CLI helpers, one journal record type, and no
    comments that only repeat the code. No feature, limit, or test was
    removed. The rustfmt settings did not change.
75. **Journals are read through a mapping.** The supervisor reads live
    journals when the cgroup is near its limit. In a Docker test the kernel
    killed the app, and then killed the supervisor too, because the
    supervisor copied an 8 MiB journal into heap memory before the app's
    memory was freed (kernel log: `reproit invoked oom-killer`). A read-only
    mapping uses page cache, which the kernel can drop. On Windows the
    writer's lock blocks reads through other handles, so the scan reads
    through the handle that holds the lock.
76. **A sink client that cannot start says so once.** The sinks take TLS
    roots from the operating system, and the client cannot start without CA
    certificates (`node:*-slim` images have none), also for a plain HTTP
    sink. Every capture then goes to the spool. The SDK prints one line that
    names the cause. The example images install `ca-certificates`.
77. **`dir://` takes any absolute path of the host.** `dir:///var/caps` on
    Unix and `dir://C:\caps` on Windows.
78. **Crash acceptance tests.** `examples/crash.sh <app>` runs each crash
    route in Docker (256 MiB, no swap) with and without `reproit run`, then
    `docker kill -s KILL`, then a `dir` sink on a mounted volume. Each
    capture must replay as `still_fails`, and as `fixed` after the edit on
    its `// CRASH` line. `examples/crash-k8s.sh <app>` runs the memory route
    in a kind pod with an `emptyDir` journal. `examples/sinks-test.sh`
    records into every sink kind and replays from it. Test-only choices:
    - The Express service runs under the Docker init process, because Node.js
      as PID 1 ignores the `SIGSEGV` that the route sends with `kill`.
    - MinIO images are no longer on Docker Hub, so the kind test uses S3Mock
      behind the same service name.
    - Kubernetes in kind does not always see the cgroup OOM event, so it can
      report the reason `Error`. The test runs the app as the main process
      and requires exit 137 and a kernel log line that the kernel killed the
      app for memory after the request.
    - The proxy can route to the previous container for a moment, so the
      script waits for three good health checks in a row.
79. **The success corpus is wired into `keep`.** "Minimize" asks to keep one
    success capture for each route, status, and effect-kind signature.
    `minimize::corpus_key` computed that key, but no command used it (a gap
    from an earlier step). `keep` now refuses a new success whose signature
    matches a kept success with another ID, and names that check. Keeping a
    kept check again, for example after a behavior change, still works.
80. **aws-lc key generation can abort on Windows under parallel tests.** In
    about one run in three on Windows, the engine test process ended with
    `0xC0000409`. A debugger stack showed aws-lc 0.47 (the newest release)
    calling `abort()` while it set up its entropy source for
    `RsaKeyPair::generate` in a test, with other tests running in parallel.
    Production never generates RSA keys: it signs with the service account
    key. A stress test of 16 threads that first use aws-lc randomness, and of
    16 threads that sign with RSA at the same time, passed 30 of 30 runs on
    Windows. So the test now makes its key with the pure Rust `rsa` crate (a
    dev-dependency already in the lock file through `jsonwebtoken`), and
    aws-lc still verifies the signature. Report it upstream if it appears in
    production.
81. **The journal costs CPU per request in both SDKs.** Decision 52 writes
    each record before the hook returns. Measured as process CPU per request
    over 30,000 requests at concurrency 8 (steadier than p99 on a busy
    machine), with the decision 47 commit `7ece407` and step 10 side by
    side: Axum record mode used 308 and 310 us against 331 and 328 us, and
    Express used 276 and 271 us against 287 and 288 us. Off mode was the
    same. So the journal adds about 19 us (Axum) and 14 us (Express) per
    request, the serialization of each record. This conflicts with "overhead
    not worse than the decision 47 baseline": single p99 gate runs on this
    loaded machine passed and failed for both apps. Decision 83 settles it.
82. **Journal writes are made cheap.** The Rust SDK serializes each effect
    record from references, outside the state lock, so concurrent requests
    do not wait on it (it had cloned each result under the lock: +34 us).
    The Node.js SDK writes journal records into the mapping itself. An
    addon call per record cost about 1 us under load, more than most
    records. The addon gives the SDK a Buffer over the journal's memory map
    (`journalBuffer`) and its layout (`journalLayout`), and `journal.ts`
    appends records with the engine's algorithm. Dates in database results
    are stored as `{"$date_ms": n}`, because `toISOString` cost most of the
    row encoding. Dates in query parameters keep the ISO form,
    because parameters are part of the call key and recordings must keep
    matching. Old `$date` values still decode. The Express middleware
    reads the request headers once. Together these removed about half of
    the journal's cost.
83. **The crash guarantee is kept, and the overhead requirement is the p99
    gate.** The owner chose this over a relaxed journal rule and over a hook
    redesign. The rule "not worse than the decision 47 baseline" is removed,
    because single p99 runs vary by more than 20 points and cannot detect a
    change of a few microseconds. The requirement is now the decision 47 p99
    gate (median of 10 interleaved runs). The CPU per request is reported
    for each step (see "Capture"). The backlog item to cut the encoding
    cost stays open.
84. **Step 11: the choices the design leaves open.**
    - **Journal size.** The journal is 256 MiB, or an eighth of the cgroup
      memory limit when that is smaller, and at least 8 MiB
      (`journal::size_for`). Written journal pages count as cgroup memory
      until the kernel drops them, so a 256 MiB journal under a 256 MiB
      limit would reach the pressure threshold with no leak. A reader takes
      the size from the file length. It keeps only the last 64 finished
      operations in memory, so a full journal is read in bounded memory, and
      it does not parse a clean journal.
    - **Wanted entries.** `wanted/<request-id>.json` holds the request ID,
      the request time, and the capture ID when an instance answers. A
      request ID has 1 to 128 letters, digits, `-`, `_`, or `.`, so it is a
      safe key and has the same text in the journal JSON. An instance first
      searches the raw journal bytes for the ID and parses records only on a
      match. It reads at most 64 entries in one check. A request that it
      does not find is checked again, because it can still be running. An
      entry older than two `want` waits is ignored, and `prune` deletes it.
      `want` deletes its entry when it ends. `want --wait` takes 1 to 120
      seconds. `REPROIT_WANTED_INTERVAL_MS` (100 ms to 30 s) makes the check
      interval shorter for tests. The engine runs the check on its own
      thread for both SDKs, through a read-only view of the journal mapping.
      The acceptance test uses an unknown request ID for "no instance had
      it". The journal unit test shows that a request that left the ring is
      not found.
    - **A wanted capture.** The journal keeps only the status and error of
      a finished operation (decision 51). So a wanted capture has `wanted:
      true`, and its expected outcome holds the status only. Compare gives
      `same` when the status is the same. `keep` stores the replayed outcome
      as expected and clears `wanted`, so the kept check compares the whole
      outcome.
    - **Success path.** The path is the route, the status, and the shapes
      of the calls (`Call::shape`): SQL without parameters, a URL without
      its query and with each path segment that holds a digit as `*`, and a
      cache command without arguments. A process remembers 4,096 paths and
      forgets them all when full. Paths are per process: there is no shared
      state between instances, so each process uploads each path once. The
      budget of 2 per route and status per 60 seconds still applies, and a
      path that the budget refuses is not remembered.
    - **Retention.** A triage item references the captures of its error
      identity. A bucket lifecycle rule cannot read triage items, so
      `reproit triage <identity>` with an option moves the failures of that
      identity from `captures/` to `triaged/`, and the rule covers only
      `captures/`. `prune` moves the failures of triaged identities that
      arrived later, deletes the other captures older than the retention
      days (by `captured_at_ms`), and deletes expired wanted entries.
      `list`, `debug`, `check`, `keep`, and `remove` read both prefixes.
      `[sink] retention_days` takes 1 to 3,650.
    - **Lifecycle rules.** `init` prints the rule as JSON for the provider
      CLI: `aws s3api put-bucket-lifecycle-configuration`, `gcloud storage
      buckets update --lifecycle-file`, and `az storage account
      management-policy create`. Each one replaces the rules of the bucket,
      and `init` says so. The test applies the S3 rule to MinIO with the AWS
      CLI. fake-gcs-server and Azurite keep no lifecycle rules, so the test
      compares the GCS rule with the rule that `google-cloud-storage` sends,
      and the Azure rule with the `ManagementPolicySchema` that
      `azure-mgmt-storage` builds.
    - **Rust error logs.** Rust cannot patch the global `tracing`
      subscriber, so the app adds `reproit::log::Layer` to its own
      subscriber. Only an event from the app's own source counts: cargo
      gives a relative path to workspace crates and an absolute path to
      dependencies. The error type is `error_log`, the frame is the file and
      line of the event, and the message is the message field and then each
      other field. `[capture]` is read once by `capture_rules()`, in record
      and replay mode, so replay counts the same failures.
    - **Overhead.** `examples/bench.sh` now also prints the median process CPU
      per request of each mode (from `ps`). Step 10 (`e35b0b9`) and step 11
      ran in alternating blocks of 2 rounds, 10 rounds each, 4,000 requests at
      concurrency 8, on the same Mac, which other work loaded (load average
      about 25). p99 added by record mode: Axum +9.9% (step 10) and +2.9%
      (step 11), Express +6.4% and +11.3%. An earlier 10-round run gave
      Express +5.7% and +9.0%. CPU of record mode over off mode: Axum 85 and
      92 us, Express 110 and 127 us. To find the cause of the Express figure,
      two direct measures followed. The call shapes of a success cost 0.16 us
      per request. Over 8,000 requests per run, alternating, Express in record
      mode used 389 and 406 us of CPU per request at step 10, and 406 and 394
      us at step 11, with 0.41 and 0.37 against 0.47 and 0.43 page faults per
      request (the larger journal ring touches new pages). So step 11 adds no
      CPU cost that this machine can measure, and less than the 25 us that
      needs a decision. The Express p99 moves between runs by more than the
      differences above. It stays the known gap of decision 47, which does not
      meet 10% reliably, and Axum passes its 5% gate.
    - **Closed.** The owner accepted this result: the Express p99 is a known
      gap that is reported and not gated, and step 11 passes the CPU gate of
      "Capture" (at most 25 us per request over the previous step).
85. **How `diff` finds the field.** A capture becomes a list of fields, each
    with one JSON value: the input (method, path, body fields, and headers)
    and then the effects of the target. Credential, transport, and request
    ID headers are not compared, because they differ on every request. An
    effect is named by its shape (`Call::shape`) and by its occurrence of
    that shape, for example `effect#2 cache GET`. So the same call aligns
    across captures when its values differ. Clock, randomness, and spawn
    effects count only by presence, because their values always differ.
    The closest success is the success of the same route with the smallest
    edit distance between the two paths of shapes. A tie goes to the newest.
    A failure diff lists input differences first, then effect differences
    in the failure's order, then effects that only the success has. An
    effect on one side only is one difference, not one for each of its
    fields. In each part, a field whose value type changed (`null` against
    a number) comes first. An identity diff lists the pairs that all
    failures share and no success has, and a changed type comes first when
    every success has the field with one type. Masks compare by their text
    and show as `<redacted>`. Masks are per process (decision 9), so two
    equal secrets from two processes show as different. Limits:
    `DIFF_LINES` (20 differences listed, the rest are counted),
    `DIFF_LEAVES` (4,096 fields read from one capture), and `DIFF_CAPTURES`
    (256 failures and 256 successes, the newest).
86. **Error logs in the Node.js SDK.** "Capture" makes an error-level log
    inside an operation a failure. The design does not say which logs count,
    where the SDK hooks them, or how a log and a thrown error rank. The
    Node.js SDK does this:
    - A log counts only when the stack holds a frame of application code
      (`appFrame` is not empty). Express's `finalhandler` calls
      `console.error` for each error that it handles, from a deferred
      callback with no app frame. Without this rule, a handled 404 would be
      a failure (decision 37).
    - Only the first log of an operation counts. It is kept apart from a
      thrown error, as `logged`, with the error type `error_log`, the app
      frame, the route, and the message cut at 1,000 characters.
    - `failureFor`: an assertion always wins. A 5xx gives the thrown error,
      then the log, then `http_<status>`. Any other status gives the log, so
      a request that logs an error and answers 200 or 4xx is a failure. The
      response does not change. A job gives its thrown error, then the log.
    - `console.error` is replaced. pino: the write function on the shared
      logger prototype (`lib/proto.js`, key `pino.symbols.writeSym`), which
      every level method of every logger and child logger calls with the
      numeric level. Levels 50 (`error`) and above count. winston:
      `Logger.prototype.write`, which every level method, `log`, and child
      logger calls with one info object. The level is
      `info[Symbol.for("level")]`, else `info.level`. `error` counts, and
      also a level that the logger's own levels rank above `error` (syslog's
      `crit`, `alert`, and `emerg`). Tested with pino 10.4 and winston
      3.19.
    - The SDK loads pino and winston through the app's `require`, as for
      `pg`. When they are not installed, nothing is patched. The hooks run in
      record and replay mode, so replay counts the same failures.
87. **Step 11 does not fit the size budget. The owner decides.** Counted as
    in decision 74, `reproit-record`, `reproit-engine`, and the CLI were
    8,997 lines before step 11 and are 10,089 after it (record 1,470 to
    1,556, engine 4,163 to 4,754, CLI 3,364 to 3,779): 1,089 lines over the
    9,000 budget. The largest parts are `diff` (engine 282, CLI 49),
    `wanted` (140), `want` (117), `prune` (116), the lifecycle rules in
    `init` (about 70), and the journal and sampler changes (about 170). No
    feature, limit, or test was removed to make it fit. The Rust SDK is
    2,232 lines and `sdk-ts/src` is 2,618, within 4,000 each.
    **Closed.** The owner set the budget to 10,100 lines after step 11, and
    to 11,500 for step 12, which ends with a trim pass (see "Build order").
88. **Five TypeScript unit tests fail on Windows, as at step 10.** On the
    Windows VM, all new step 11 tests pass (log hooks and call shapes), and
    the kept checks of both examples replay through the AppContainer as
    expected (3 `still_fails` and 7 `same` each). Five older tests fail. The
    test files and the code they exercise are the same as at step 10
    (`e35b0b9`):
    - The app frame test builds a POSIX `file://` URL, which Node.js on
      Windows rejects ("File URL path must be absolute").
    - The Express and Fastify round trips replay a fixture under
      `sdk-ts/test`, which the AppContainer cannot load. Decision 43 says
      the app and the SDK must be inside the project.
    - Two shutdown tests send `SIGTERM`. On Windows that ends the process
      with no signal listener.
    The examples on Windows also need the SDK installed from `npm pack`,
    because the AppContainer does not follow the `file:` link that npm
    makes (decision 43). The step 10 tree (`e35b0b9`) on the same VM fails
    the same five tests and passes the other five, so step 11 did not cause
    them. They are test harness gaps for a later step, not product
    failures.
89. **A prefix operation that diverges no longer hides the target.** The
    step 12 trial changed the SQL of `POST /orders`, and then every older
    capture whose prefix held that route was `diverged`, also for an
    unrelated target. Now the call without a recording gets the divergence
    error as before, so that operation ends, and replay goes on with the next
    operation and the target. The divergence counter of the replay server
    tells which operation diverged. A divergence in the target is still
    `diverged`. Otherwise compare runs as usual and then keeps only the
    verdicts that the ended operation cannot fake: `still_fails` (the bug
    happens with the current code) and `same`. Any other verdict (`fixed`,
    `changed`, `different_failure`) becomes `diverged`, with the prefix
    reason and the verdict the target gave, because the state of the ended
    operation can decide it. A divergence at a database or cache call goes
    to seeded replay (decision 95), which runs the changed call for real.
90. **Revision fail-open in both SDKs.** `reproit::init!()` now uses
    `option_env!`, so a build without the build script still compiles. The
    engine takes the embedded revision, else `REPROIT_REVISION` at start
    (one rule for both SDKs). Without a valid one, record mode stays off,
    the app runs, and the SDK prints one line that names `REPROIT_REVISION`
    and says to set it to the commit SHA at build or start.
91. **Express errors that reach the final handler.** Express 5 gives a thrown
    error to the router's later layers, and to its final handler when no
    layer is left. The SDK noted it only in a later layer, so an error in the
    last route was `http_500` with no type or frame. The SDK now also wraps
    the final callback of `Router.prototype.handle`, once per request. The
    regression test checks the error type and message.
92. **`diff` and `want`.** With no stored success of the route, `diff` says
    how to get one: find the request ID of a good request in the logs and run
    `reproit want <request-id>`. `want --wait` takes 10 to 120 seconds
    (`WANT_WAIT_MIN`): a shorter wait ends before most instances read the
    sink once. The native addon copy deletes the old file first, because
    macOS kills a process (`SIGKILL`) that loads a signed library that was
    overwritten in place.
93. **Seeded replay: what the recording adds.**
    - **Column origins.** A database result gets `origins`, one entry for
      each result column in column order: `{"name", "table", "column"}`, with
      `table` and `column` null for a computed column. A table outside the
      `public` schema is `schema.table`. The SDKs read the table OID and
      column number from the Postgres row description (`sqlx`:
      `PgColumn::relation_id` and `relation_attribute_no`, `pg`: `tableID`
      and `columnID`) and map them to names with one catalog query for each
      new table OID, cached for the process. That query is driver work: live
      and not recorded. A result also gets `server_version_num` (from the
      same catalog work, once per process), so seeded replay can start the
      recorded major version. Replay never runs the catalog query.
    - **Spans.** `Operation.span` holds `start_us` and `end_us`, microseconds
      on a monotonic clock from the start of the recording process. The
      journal `begin` and `end` records carry `at_us`, so crash and wanted
      captures have spans too. Older captures have no span, and their
      operations never overlap.
94. **Seeded replay: the SDK side.** The CLI starts the app in replay mode
    with `REPROIT_SEEDED_POSTGRES` (the directory of the Postgres socket
    `.s.PGSQL.5432`), `REPROIT_SEEDED_DATABASE`, and `REPROIT_SEEDED_REDIS`
    (the Redis socket path). With them set:
    - A database or cache connect opens a real connection to these sockets as
      user `reproit` with no password, whatever URL the app gives (in replay
      it is a mask). Driver work runs live.
    - Each database and cache call runs live, and the SDK sends the call and
      its result in the record format (with `origins`) as `seeded` on the
      effects channel, with no reply. The app gets the live result.
    - Every other call (HTTP, clock, randomness, environment, crypto,
      timers) replays from the recording as in strict replay.
    - Migrations at startup run live, so the schema exists.
    - The SDK runs operations that the CLI starts before an earlier one ends
      at the same time (`ControlChannel::start` and `next_outcome`).
95. **Seeded replay: the CLI side.**
    - **When.** `check` runs strict replay first. When a call to the
      database or the cache had no recording (in the prefix or the target),
      it runs seeded replay. `check --seeded` runs it at once.
    - **Servers.** With Docker or Podman, `postgres:<major>-alpine` (the
      recorded major, else 17) and `redis:7-alpine` in containers that the
      CLI removes at the end. Else the `[seeded]` binaries: `postgres`, the
      directory with `initdb`, `postgres`, and `psql`, and `redis`, the
      `redis-server` program. They listen on Unix sockets in a private
      directory. Docker Desktop on macOS cannot share a Unix socket with the
      host, so there the containers publish a port on `127.0.0.1` only.
    - **The app sees only sockets.** The CLI relays the app's connections
      from sockets in the replay directory to the servers, so the app needs
      no network in any case, and the sandbox stays as it is.
    - **Schema.** The app's migrations run at startup. `[seeded] migrate` is
      a command for apps that create the schema another way (Prisma:
      `npx prisma migrate deploy`). It runs in the sandbox before the app
      starts, with `DATABASE_URL` set to the seeded database.
    - **Rows.** After the startup, the CLI reads the schema with `psql`
      (columns, types, `NOT NULL`, defaults, primary and unique keys,
      sequences) and writes each recorded row: every row of a `SELECT`
      result with origins, in operation start order and then effect order.
      Rows that a write returned (`RETURNING`) are not seeded: they show the
      state after an operation that replay runs again. A row is keyed by
      its primary key values. The first recorded value of a row wins, because
      later reads can show the changes of the operations that replay runs
      again. Writes are upserts (`ON CONFLICT DO UPDATE`), because a startup
      that inserts fixed rows must not hide the recorded state. A column
      that no read returned gets its default, or a typed zero when it is
      `NOT NULL` with no default. The zero fills only a new row: the upsert
      never replaces a value the startup wrote with it. A row without all
      its primary key columns cannot be placed, so it is skipped. Foreign key checks and triggers
      are off while seeding (`session_replication_role = replica`). Each
      sequence then starts after the largest seeded key.
    - **Cache.** A key is written when its first recorded command is a
      read (`GET`, `MGET`, `HGET`, `HGETALL`), with the value that read
      returned. A nil reply writes nothing. A key whose first command was
      a write is made again by the replayed write. The capture holds no
      remaining TTL (a recorded read does not return it), so a seeded key
      has no TTL. A bug that needs a key to expire during the replay is a
      known limit.
    - **Runs.** Operations whose spans overlap run at the same time, in
      recorded start order. A capture with overlap runs 20 times
      (`SEEDED_RUNS`), each in a new database and an empty Redis, with a new
      app process. The verdict is `still_fails` when any run fails, `fixed`
      only when every run passes, and `diverged` or `incomplete` when any run
      gives that. All runs of one capture together have 120 seconds
      (`SEEDED_TIME`). Rows and keys above 10,000 (`SEEDED_ROWS`) make the
      result `incomplete`.
    - **Verdict.** The same labels, with `seeded: true` in JSON and
      `(seeded)` in text.
96. **Seeded replay: when the result is `incomplete`.** The design says a
    result that depends on a value that could not be seeded is incomplete.
    Postgres cannot say which rows a query would have read in production,
    so the CLI uses these rules on each live database call, named by the
    tables the SQL names:
    - A table is **known in full** when a recorded `SELECT` read only it
      with no filter: no `JOIN`, `UNION`, `FETCH`, or `HAVING`, a `WHERE`
      that holds only `1=1` (Prisma writes `WHERE 1=1`), an `OFFSET` of 0,
      and a `LIMIT` above the number of rows that came back. The values of
      `LIMIT $n` and `OFFSET $n` come from the recorded parameters.
    - A `SELECT`, `UPDATE`, `DELETE`, or `WITH` statement on a table that is
      not known in full must address seeded rows: its parameters must hold
      every column of a unique key (the primary key or another, such as an
      email) of a seeded row of that table. Else it can miss rows that
      production has.
    - A computed column (no origin) over a table that is not known in full
      can differ from production, so it is incomplete too.
    - A result column that holds a default or a typed zero (no recorded read
      gave its value) is incomplete.
    - An `INSERT` is not checked: it reads no existing rows, except through
      a unique key, which is a known limit.
    The rules can be wrong when a parameter equals a seeded key by chance.
    They never turn a missing row into `fixed`.
97. **Seeded replay on Windows is `unsupported`.** Node.js on Windows
    connects to a path as a named pipe, not a Unix socket, and the
    AppContainer has no loopback network, so the app cannot reach the seeded
    servers in the sandbox.
98. **"The app closed the replay connection" did not reproduce.** The step
    12 trial reported it for Node.js prefix replay on longer histories, and
    kept no capture of it. The message means that the app process ended
    while an operation ran, and the CLI prints the app log tail with it.
    These all replayed with the expected verdicts: every capture the trial
    left (Express and Fastify, prefixes of up to 8 operations, on macOS with
    Node.js 26); full prefixes of 64 operations on Node.js 22 on macOS and on
    Linux through the seccomp sandbox; mixed histories with JSON bodies,
    `fetch`, Redis writes, a caught database error, and a route that throws;
    concurrent requests; a 12 second idle gap that lets driver timers fire;
    and 19 random histories of 19 to 90 requests on Express and Fastify
    under Node.js 22 on Linux. Two real defects came up on the way and are
    fixed: a prefix operation whose code changed hid the target (decision
    89), and macOS killed the app at startup after a native addon rebuild
    (decision 92). `sdk-ts/test/prefix.test.ts` is the regression test for
    both trial reports: it replays a full 64 operation prefix, and a prefix
    whose code changed.
99. **Seeded replay in the Rust SDK.** Origins come from the row
    description of the first row, so a result with no rows (and `execute`
    and `raw_sql`) has `"origins": []`, which seeds nothing. One catalog query
    reads each new table OID. A process caches at most 1,024 tables and
    starts again when the cache is full. The server version is read once per
    process. A failed catalog read leaves `origins` out, and the CLI treats
    the result like one from before origins. `CONNECT` is a database or cache
    call, so it runs live and is reported as seeded. It names no table, so
    decision 96 ignores it. A call outside any operation runs live and is not
    reported. The replay dispatcher reads `run` messages on a thread and runs
    each operation as its own task (`ControlClient::try_clone`). The origins
    path costs about 2.5 to 3 us of CPU per query (6 columns, release build).
100. **Seeded replay in the Node.js SDK.** The span clock is
    `process.hrtime.bigint()` from SDK start. `pg` asks the catalog once for
    each new table OID, on the app's own connection, as driver work. The
    cache holds 1,024 tables and never removes one, so a result encoded
    later still finds its tables. A failed lookup records `origins: null`
    ("not known", unlike a computed column), and after 8 failures the SDK
    stops asking. A seeded call sends the record form, `{"ok": ...}` or
    `{"error": ...}`. In seeded replay `pg` points the client at the seeded
    socket. node-redis keeps its options in private fields, so the SDK
    rewrites them in the static `RedisClient.factory` that `createClient`
    and the client pool call. ioredis rewrites them in `connect`. Redis
    Cluster, Sentinel, and `pg-native` are not seeded.
101. **Extra clock reads in seeded replay.** With a live database, drivers
    and ORMs read the clock a different number of times (Prisma times each
    query), which is not a change in the app. In seeded replay a clock read
    with no recording gets the latest recorded value of the same clock in
    that operation, or its first one. Strict replay still diverges. Random
    values are never repeated: a new random call still diverges.
102. **The five Windows TypeScript failures of decision 88 are fixed
    (step 12).** They were test harness gaps, not product failures. The
    suite passes on the Windows VM, macOS, and Linux.
    - The app frame test builds its paths with `resolve` and its URL with
      `pathToFileURL`, so every OS gets an absolute path.
    - The Express and Fastify round trips copy the SDK, the fixture app, and
      the packages it needs into the temporary project, so the AppContainer
      reads only the project (decision 43) and the real sandboxed replay runs
      on Windows. A fresh copy starts in up to 16 s on the VM, so the test
      waits up to 60 s.
    - On Windows, `kill("SIGTERM")` is `TerminateProcess`: no listener runs
      and the SDK cannot drain. On Windows the product guarantees only the
      exit path of decision 66: a clean exit spools the queued captures and
      the next start uploads them. The app listener test expects an end by
      `SIGTERM` with no handler output there, and the stopped sink test ends
      its first run with a clean exit over IPC. Unix keeps `SIGTERM`.
103. **Seeded acceptance test, and seeded replay after any strict verdict.**
    Both examples have items with stock, `POST /orders`, and a cached
    `GET /summary` (see `examples/README.md`). Bug E is a race: an order
    reads the stock and subtracts in a second statement, and the fix is an
    atomic update. Bug F is a stale cache: an order does not delete the
    summary, and the fix is `DEL summary`. Assertions catch both.
    `examples/seeded.sh <app> [containers|local|both]` records them and
    checks `still_fails (seeded)` before each fix, `fixed (seeded)` after it,
    and `incomplete` for a read of a table that no capture read (`coupons`:
    `GET /items` reads `items` in full, so a missing item is known). The user
    logs in from another app process, because a login reads `users` by
    email and a seeded row from another read may lack it. The new-call step
    of `examples/acceptance.sh` now makes a random UUID, since a new database
    call goes to seeded replay. `check` first ran seeded replay only when the
    strict verdict was `diverged`. A fix in a prefix operation (a cache
    delete) ends that operation, and the target then reads recorded state
    that the current code no longer makes, so strict replay gave a false
    `still_fails`. Now `check` runs seeded replay whenever a database or
    cache call had no recording, whatever the strict verdict.
104. **Seeded replay keeps the recorded order of state calls.** Running
    overlapping operations at the same time was not enough: in Express the
    race came back in only 3 or 4 runs of 20, so 20 runs could all pass and
    give a false `fixed`. Each effect now records `at_us`, when the call
    finished, on the span clock. In seeded replay, before each live database
    or cache call (not a connect), the SDK asks the CLI for its turn on a
    short connection of its own, so a waiting call blocks no other
    operation. The CLI lets the `k`-th state call of an operation run when
    every state call recorded before it in the other driven operations is
    done: that operation asked for its next turn or ended. So a read and a
    write of two orders happen in the recorded order, and a race repeats in
    every run. A fix may change how many calls an operation makes, so a call
    with no recorded position runs at once, and a turn waits at most 2
    seconds (`TURN_WAIT`). A capture without call times keeps no order.
105. **One npm package carries every native binary.** `@reproit/sdk`
    carries the engine addon and the `reproit` CLI for linux-x64-gnu,
    linux-x64-musl, linux-arm64-gnu, linux-arm64-musl, darwin-x64,
    darwin-arm64, and win32-x64, and `bin/reproit.js` runs the CLI for
    `npx reproit`. No registry was available to test optional packages per
    platform. The package is about 50 MB packed and 121 MB unpacked (each
    CLI 9 to 11 MB, each addon 6.5 to 8 MB). Packages per platform can make
    the install smaller later. The Rust SDK package is now named `reproit`,
    as the `reproit::` paths are.
106. **The SDK finds its binary by platform and C library.**
    `src/platform.ts` names the platform as `<os>-<arch>`, and on Linux adds
    `-gnu` or `-musl`: a glibc process reports `glibcVersionRuntime` in
    `process.report`, and a musl process does not. A missing binary gives one
    error that names the platform and lists the prebuilt ones.
    `bin/reproit.js` passes `SIGTERM` on to the CLI, because a container stop
    sends it only to the first process.
107. **Each target builds where it builds natively.**
    `sdk-ts/scripts/prebuild.sh` builds macOS on the Mac, glibc Linux in
    `rust:1-bookworm` (glibc 2.36 or later, as in `node:22`), musl Linux in
    `rust:1-alpine` on x64 and arm64 hosts, and Windows on the VM. The musl
    addon links musl dynamically, because Node.js loads it into a musl
    process. `examples/install-test.sh` installs the packed SDK in `node:22`
    and `node:22-alpine` with no Rust, on x64 and arm64, and on Windows, then
    records a failure and replays it with `npx reproit check`.
108. **`init` never guesses a start command.** It reads `scripts.start`,
    then `node <main>`, or the single binary that `cargo build` makes (the
    one `[[bin]]`, or the package when `src/main.rs` exists). Without one it
    writes no `start` line and prints what to add. `keep` of a success whose
    path a kept check covers names that check and tells how to run it.
109. **The journal and the spool hold only redacted data.** The engine
    redacts each journal record before it is written, in both SDKs, with the
    masks of the capture redaction of the same process. Records come in
    causal order, so a secret is known before a later record holds it. A
    crash or wanted capture made from the journal is redacted again before
    upload, and masking a mask changes nothing. Spool files hold redacted
    captures (decision 62).
110. **Streaming journal redaction.** Each process keeps the secrets it has
    seen (credential header values, `[redact] fields` values, environment
    values, URL passwords), at most 4,096 (`JOURNAL_SECRETS`). When full,
    the oldest request secret goes first and environment secrets last. One
    scan finds known secrets of 4 characters or more, their SHA-256 digests
    (crypto calls store them), the `"field"` keys, and the secret header
    names, with a rolling hash of the last four bytes and a 32 KiB bitmap.
    With no hit, the record is written as it is. Known secrets are replaced
    in the bytes. Anything else (an environment read, a raw body with a
    pattern, an HTTP body when a field rule has no key, a rule value not yet
    known) is parsed and redacted with the capture rules. Clock, randomness,
    timer, and spawn effects are not scanned. Known limits: a secret that
    appears before the record that reveals it, a secret forgotten after the
    cap, and a secret shorter than 4 characters outside a rule's place stay
    in the journal.
111. **The Node.js journal scan.** JavaScript keeps no rules. It sends to
    `redactRecord` every begin, input, environment, and HTTP record, every
    record longer than 256 UTF-16 units (there the native call costs less
    than a JavaScript scan), and any other record where its scan of the
    engine's patterns hits. The engine returns the record, `=` for no change,
    or nothing, with the pattern changes since its last answer.
112. **Private files, deletion, and `journal_mib`.** Journal and spool files
    use mode 0600 in a 0700 directory on Unix, and a protected ACL with one
    entry for the process user on Windows. After Rust `serve` or
    `shutdown()`, or a Node.js exit with code 0, the SDK spools the queued
    captures, marks the journal clean, and deletes it when no operation is
    unfinished, no fatal error was journaled, and the spool is empty. A
    Node.js `SIGTERM` drain only marks it clean. `[capture] journal_mib`
    takes 64 to 16,384. The size is the smaller of it and an eighth of the
    cgroup limit, and at least 8 MiB, and readers accept 8 MiB to 16 GiB.
    Measured against `369f477` (4 rounds of 4,000 requests at concurrency 8,
    alternated blocks, loaded Mac): journal redaction adds about 17 us
    (Axum) and 14 us (Express) of CPU per request.
113. **The step 12 trim pass.** Step 12 brought the three crates to 12,348
    counted lines (decision 74 rule). Two trim rounds, each on disjoint
    files, brought them to 11,462. The fixes of decisions 114 to 117 added
    188 lines, and a third round on disjoint files took them out again. The
    final count is 11,483: record 1,577, engine 5,828, CLI 4,078. The Rust
    SDK is 2,586 lines and `sdk-ts/src` 3,132. The trims merged
    near copies (one row walk and one key helper in `seed.rs`, one journal
    read state, crash and wanted captures made by the recorder, one argument
    path for MCP and the commands, one `print` for command output, one
    `Replay` value for the replay and compare flow), removed one-use types
    and comments that restated code, and changed no rustfmt setting. No
    feature, limit, error meaning, or test was removed. Small behavior
    differences, all reviewed: some error texts are worded differently (MCP
    argument errors, the `port` secret refusal now uses the `keep` text),
    `REPROIT_FAULT` names are lowercase only, the unseeded-column check skips
    a column whose name two result columns share (as the row seeding does),
    and the CLI sends the app a shutdown message after a prefix operation
    fails. The third round also made the journal reader use the buffer's
    prefix ring, so a journal capture cuts its prefix by the same estimated
    bytes as a live capture, and it fixed the Azure list query order, which
    `SharedKey` signing of a second list page needs.
114. **Three regressions found by the final acceptance runs.**
    - Journal redaction replaced a known secret anywhere in a record, also
      in SQL text, while capture redaction masks only a database call's
      parameters. `S3_BUCKET=attachments` turned the migration's table name
      into a mask, so crash captures made from the journal diverged at
      startup (`crash.sh todo-axum`, `sinks-test.sh`). The journal now skips
      the `sql` string of a database effect. Regression test:
      `sql_text_keeps_an_environment_value`.
    - Since the Node.js SDK runs operations at the same time (decision 94),
      a worker thread always waits for the next operation. After an uncaught
      error, Node.js waits for that thread at exit, so the app hung until the
      CLI's 60 second limit and a crash looked like a different failure
      (`crash.sh todo-express`). In replay the SDK now closes the control
      channel on `exit` (`closeControl`), which wakes the thread.
    - The CLI killed local seeded Postgres with `SIGKILL`, so each run left a
      shared memory segment, and macOS refuses new servers after 32. It now
      stops Postgres with `pg_ctl stop -m fast`. The local server test checks
      a clean exit.
    Also: `finding-bugs.sh` still allowed 8 seconds for a 10 second `want`
    (decision 92), and the `minio/minio` image can no longer be pulled from
    Docker Hub, so the example services need a MinIO image that is already
    present on a new Linux host.
115. **A capture waits for the operations that overlapped its target.** In
    the step 12 outside trial, the order that took the last unit ended after
    the failing order. A prefix held only operations that ended before the
    target, so it missed that order, and seeded replay gave a false `fixed
    (seeded)`. Now, when a capture is chosen while other operations with no
    parent are open, the SDK waits for them, and each joins the prefix when
    it ends. An operation that starts after the target ended does not join.
    The wait ends after `CAPTURE_WAIT` (5 seconds) or at shutdown, within the
    prefix limits, and the capture goes with what has ended. In Rust the
    thread `reproit-captures` ends a wait by time. In Node.js the saved real
    `setTimeout`, unref'd, ends it, and a `SIGTERM` drain sends waiting
    captures at once. Record mode adds one list check (Rust) or one counter
    change (Node.js) per request. Known limit: a Node.js request that a
    client stops before the response ends stays counted as open, so later
    captures wait the full 5 seconds.
116. **A replayed timer needs the same delay.** A timer's call key is its
    kind only (recorded order decides). The `pg` pool arms a 10 second idle
    timer inside the app's operation when it releases a client. In record
    mode it never fired during the request, so it was never recorded. In
    replay it took the app's recorded 300 ms timer, the app's own timer then
    had no recording and never fired (decision 35), and replay hung until the
    operation limit. The matcher now gives a timer only a recording with the
    same `delay_ms`.
117. **The step 12 outside trial (Fastify, Prisma 7 with the pg adapter,
    Redis).** A fresh agent built the app from `README.md` and `--help`
    only. Crashes, caught and logged errors, and dependency responses worked
    as designed. Its findings and the decisions:
    - Fixed: a false race proof (decision 115). `keep` now decides with the
      same strict then seeded replay as `check`, so a fix that changes a
      database or cache call can be kept. The minimizer replays strictly, so
      a check decided by seeded replay is kept unshrunk. `[seeded] migrate`
      runs once per `check` into a template database that each run copies,
      because Prisma's migration took most of each run's time. A table that
      the capture read but the seeded schema lacks stops seeded replay with a
      message that names `[seeded] migrate` (it showed only `clock wall`).
      The help shows `reproit`, not the platform binary name. `init` does not
      call `@prisma/client` unhooked when `@prisma/adapter-pg` is a
      dependency. The README now says that recording is the default, that a
      revision needs a git commit or `REPROIT_REVISION`, that the SDK is an ES
      module, when `[seeded] migrate` is needed, how `want` and the capture
      rate limit behave, and that `diverged` proves nothing and does not
      block unless `[check] block` lists it.
    - Kept as designed: `diverged` does not block by default (`[check]
      block`), one failure capture per error identity per minute, and an
      error identity with a line number (a moved line gives
      `different_failure`).
    - Backlog: multi-line errors in `list` and `triage` tables, `diff` for
      concurrency and for masks of one value from two processes, `keep`
      stopping at the first failure of several IDs, and `init` adding the
      middleware.
118. **`[seeded] postgres` must hold `pg_ctl`.** Local seeded Postgres stops
    with `pg_ctl stop -m fast` (decision 114). A directory with only
    `initdb`, `postgres`, and `psql`, as the README first listed, made the
    stop fail without a message, and Postgres was then killed and leaked its
    shared memory (found on Linux). The CLI now refuses a directory that
    lacks any of the four programs, and the README and `seeded.sh` name all
    four.
119. **The second step 12 outside trial.** A fresh agent built the same
    Fastify, Prisma 7, and Redis app from `README.md` and `--help` only, on
    commit 374826e. All five bugs went from `still_fails` to `fixed` and were
    kept. The race and the stale summary went from `still_fails (seeded)` to
    `fixed (seeded, all 20 runs)`. Its findings and the decisions:
    - Fixed: error messages were not scrubbed, so a logged Prisma error put
      absolute home paths (and could put a secret) into kept checks, which
      are committed. Capture redaction now masks known secrets in each
      outcome's error message and replaces the home directory with `~`
      (not when the home is `/`). The message is not part of the error
      identity, so compare does not change.
    - A known limit, now in the README: the agent changed stock by hand
      between attempts, so an older race capture seeded the wrong state and
      the unfixed code got `fixed (seeded)`. The required `still_fails`
      check before the fix caught it (see Known limits).
    - Kept as designed: a correct 502 is still a 5xx and so a failure, and
      a check decided by seeded replay is kept unshrunk (decision 117).
    - Backlog: `init` writes `port` and no middleware and does not detect
      Prisma for `[seeded] migrate`, `want` reports "no instance had it" for
      a request that already became a capture, `diff` lists environment and
      clock noise and does not show concurrency, multi-line errors in table
      output, and no `x-request-id` in responses.
120. **Step 12 overhead: Axum passes, Express is at the CPU limit. The
    owner decides.** Measured on the M1 Ultra (loaded by other work, load
    average about 10 to 14), release builds, `examples/bench.sh` in
    alternating blocks of 4 rounds of 4,000 requests at concurrency 8,
    final source against step 11 (`024efc3`, built with a revision):
    - **Rust p99 gate:** passes. The 10-round gate run gave -3.4% (target
      5%).
    - **Node.js p99 (reported, not gated):** +22% in the 10-round run, about
      1.2 ms on an off-mode p99 of about 5.3 ms. Step 11 in the same blocks
      moved between -15% and +36%.
    - **Axum CPU per request:** +20 us over step 11 (4 paired blocks, block
      differences 10 to 30). Within the 25 us gate.
    - **Express CPU per request:** +19, +46, +24, +26, +26, and +25 us over
      step 11 in six alternating runs (4 to 8 paired blocks each). The
      pooled mean is about 27 us, at or just over the 25 us gate, and block
      differences range from 5 to 55 us.
    - **Where it goes:** a build with Node.js journal redaction switched off
      (decisions 109 to 111, which the owner added to step 12) measured 26 us
      less than the same build with it, and 8 us above step 11. Unloaded,
      each redaction call costs 0.3 to 1.4 us, and a request makes about 3.5
      native calls, of which 70% return a rewritten record (the begin record
      with the masked `authorization` header, most query results). Two
      alternatives measured no better: scanning long records in JavaScript
      (+48 us) and sending every record to the engine (+25 us). The addon
      now returns one string instead of an array, which measured the same
      and allocates less.
    By the "CPU cost" rule in "Capture", a step may add more than 25 us only
    with a reason in this log and the owner's acceptance. The reason is the
    journal privacy requirement. Further cuts need a design change, for
    example masking known secrets in JavaScript with masks the engine gives,
    which decision 111 rules out today.
    **Closed.** The owner accepted about 27 us for Express. The reason is
    journal privacy. Decision 111 stays: redaction lives in one place, the
    engine. The backlog item for native Node.js bookkeeping now also covers
    the journal redaction calls.
121. **The prefix regression test runs in the project, as decision 102
    asks.** On Windows, `test/prefix.test.ts` (decision 89) replayed its
    fixture from `sdk-ts/test`, which the AppContainer cannot read, so it
    gave `different_failure`. The round trip helper that copies the SDK,
    the fixtures, and the needed packages into the temporary project is now
    `test/project.ts`, used by both tests, and the prefix test waits up to
    60 seconds for a fresh copy to start.
122. **The drain test allows for the time the spool writes take.** On the
    Windows VM, `drain_spools_what_cannot_upload_after_the_limit` took 5.62
    to 5.77 s in three runs alone, against 5.3 s (the 5 s drain plus a
    300 ms margin). Those runs had a nearly full disk (decision 123). The
    wait itself ends at 5 s as specified. What follows it is the spool
    writes, one new file with an owner-only ACL (decision 112) for each
    capture left, and "Upload" bounds the wait, not the disk. The test now
    times the same 16 writes to another spool and adds that time to its
    bound, so it still fails if the drain waits past its limit. With free
    disk the three runs alone took 5.04 to 5.05 s, with 40 to 42 ms of
    spool writes. The product is unchanged.
123. **The TypeScript tests delete their temporary folders, and find the
    test server on Windows.** Each app run in a test leaves a 256 MiB
    journal (decision 84), which Windows allocates in full. Six test files
    left their folders, so repeated runs filled the disk of the Windows VM,
    and the journal and seeded tests then failed with "not enough space".
    `tempDir` in `test/project.ts` now makes each folder and deletes it when
    the test process exits, and removes a linked `node_modules` as a link.
    `seeded.test.ts` looked for `replay_server` without `.exe`. On the
    Windows VM the suite now passes 29 of 31. The other 2 need Docker,
    which the VM does not have, and pass on macOS and Linux.
124. **Trial 3, and a cut message keeps no part of a home path or secret.**
    A fresh agent repeated the outside trial on the final product code
    (tarball of `41e6751`) from the README and `--help` only. All five bugs
    reached `fixed (seeded)`, the race and the stale summary over all 20
    runs, after `still_fails` before each fix. Its friction log found one
    privacy defect: the SDKs cut an error message at 1,000 characters
    before the engine scrubs it, and a cut inside `file:///Users/...` left
    the start of the home path, which the full-path replacement could not
    match. The same cut can split a secret. The engine now also replaces
    the start of the home path or of a secret when a message ends with it
    (at least 2 characters). Fail closed: a message that happens to end
    that way loses a few characters. The README now says that a wrong
    result needs a new capture after the assertion is added. Other friction
    stays in the backlog: line numbers in the error identity make older
    captures `different_failure` after an edit above them, and `check` does
    not say which call made it change to seeded replay. Three lines in
    `redact.rs` and one in `serve.rs` were shortened to keep 11,500.
125. **Trial 4: the first check of a wrong result must be seeded.** A fresh
    agent repeated the outside trial on the final tarball (`4be1a43`). All
    five bugs reached `fixed (seeded)`, and the kept checks held no home
    path in any form. One gap: a capture of a 20-request race gave
    `fixed (seeded)` on the unfixed code. Its plain check before the fix
    gave `still_fails`, but that is strict replay of the recorded answers,
    so it does not show that seeded replay brings the bug back. A capture
    of 2 concurrent orders gave `still_fails (seeded)` before the fix and
    `fixed (seeded)` after. The README now tells the user to run the first
    check with `--seeded`. Why seeded replay did not reproduce the larger
    race is not yet known and is in the backlog. Other friction from trial
    4 (slow seeded checks, large kept files, seeded replay for fixes that
    change no database call) repeats earlier reports.
126. **A pass after a stalled turn is `diverged`.** Decision 125's false
    `fixed` came from the order gate (decision 104). In the trial app, 20
    concurrent Prisma orders shared a small connection pool, and the
    recording ordered their queries by when each got a connection. In
    replay, an order that held a connection waited at the gate for a turn
    that belonged to an order still waiting for a connection. After
    `TURN_WAIT` the gate let the call run anyway, so the run left the
    recorded order, the target read the stock after the other orders, and
    answered 409: `fixed (seeded)` on unfixed code (161 stalls in 20 runs).
    A fix that makes more or fewer calls does not stall: an extra call runs
    at once, and a missing one is released when its operation ends. The
    gate now notes the first stalled operation in `SeededCalls`. A run that
    stalled and failed keeps its verdict, because a failure is real in any
    order. A run that stalled and passed (`fixed` or `same`) gives
    `diverged`: "seeded replay could not keep the recorded order of the
    overlapping requests". The example apps do not stall with 2 concurrent
    orders, the size `examples/seeded.sh` uses. With 20 they stall like the
    trial app: before the fix a run that fails gives `still_fails` and one
    that stalls and passes gives `diverged`, and after the fix a stalled
    run gives `diverged`, never `fixed`. On the
    trial's unfixed code the capture now gives `diverged (seeded)`. The
    README says to capture such a race again with fewer concurrent
    requests. To keep 11,500, `ReplayServer::divergence` became
    `divergence_since(0)`, and four single-use helpers were inlined.
127. **Trial 5 on the final source.** A fresh agent repeated the outside
    trial on the tarball of `3270e3e` from the README and `--help` only.
    All five bugs gave `still_fails` before the fix and `fixed (seeded)`
    after it, the race and the stale summary over all 20 runs, and the
    kept checks held no home path in any form. Its friction repeats earlier
    trials and stays in the backlog: an intended 5xx counts as a failure,
    kept checks hold every earlier request of the process, `diff` does not
    show the concurrent request of a race, `init` asks a question without
    `--redact` and does not explain `[app] port`, and checks run seeded
    for fixes that change no database call.
128. **Minimizing keeps the requests that overlapped the target, and the
    network-off rerun.** `keep` minimizes a failing check by strict replay,
    which answers every call from the recording, so it found the concurrent
    order of a race unneeded and removed it. The kept race check then gave
    `fixed (seeded)` on unfixed code, in a single run, because no overlap
    was left. `removable_prefix` now keeps every request whose span
    overlaps the target's. The same race now minimizes from 6 to 1 prefix
    operations, keeps the concurrent order, and gives `still_fails
    (seeded)`. A kept stale summary can still lose the reads of removed
    requests and then give `incomplete`, which decides nothing but proves
    nothing false. Network off: on strix, a `postgres:17` container with
    `--network none` (only `lo`, DNS fails) ran `reproit check --seeded` of
    unminimized kept checks with local Postgres and Redis. The replay ran
    to a verdict, but it was `diverged`: the example app's startup S3 call
    is signed with SigV4 over a user agent that names the OS and Node.js
    version, so a capture recorded on macOS cannot match it on Linux. That
    is a limit of replay across platforms, now in the backlog. The sandbox,
    the relays, and the server start are unchanged since the passing Linux
    run on `374826e`, which recorded and replayed on the same host.
129. **Network-off seeded replay on the final source.** On the Mac, with
    record and replay on the same platform, `reproit check --seeded` ran
    inside a `sandbox-exec` profile that denies every outbound IP
    connection except loopback (`fetch` gave EPERM, `curl` failed), with
    local Postgres 17 and Redis binaries. The race and the stale summary of
    `todo-express` gave `still_fails (seeded)` before the fix and `fixed
    (seeded)` over all 20 runs after the two fix edits. The product's own
    sandbox cannot start inside another one, so these checks ran with
    `--no-sandbox`, and the outer profile was the network boundary for the
    CLI, the app, and the servers.
130. **Trial 6 on the final source.** A fresh agent repeated the outside
    trial on the tarball of `a99c175` from the README and `--help` only.
    All five bugs gave `still_fails` before the fix and `fixed` after it,
    the race and the stale summary `fixed (seeded)` over all 20 runs, and
    the kept checks held no raw home path. Its friction repeats earlier
    trials and stays in the backlog: `init` writes `port = 8080` without
    reading the app and no `[seeded] migrate` for Prisma, a kept check
    holds every earlier request of the process, `diff` is noisy, `list`
    prints multi-line errors, and a home path becomes `file://~/...`,
    which is not a valid URL.

131. **The step 12 adoption trial, and why step 13 has sink setup rules.** A
    fresh agent acted as a team lead who decides whether to adopt Repro It
    (`~/code/reproit-adoption-trial-step12/REPORT.md`, outside the repository). It
    built an Express, Postgres, and Redis service, deployed it in Docker with
    `reproit run`, a memory limit, and a MinIO sink, and rejected Repro It.
    The README did not say how to set a MinIO endpoint, the slim image had no
    CA certificates, so the sink client could not start, and after the
    trial added them `reproit list` got a 403 from MinIO with no hint. So no
    capture reached the sink, and `check`, `keep`, retention, deletion, and
    CI stayed unproven. Its concerns: a 51.8 MB SDK tarball, extra CA
    certificates in the image, the journal storage policy, and disk-full
    behavior that nobody measured. The sink setup rules in "Adoption" answer
    each of these.
132. **S3 endpoint and region.** The `s3` sink takes the endpoint from
    `[sink] endpoint`, then `AWS_ENDPOINT_URL_S3`, then `AWS_ENDPOINT_URL`,
    then `https://s3.<region>.amazonaws.com`. The region comes from `[sink]
    region`, then `AWS_REGION`, then `AWS_DEFAULT_REGION`, then `us-east-1`.
    The design does not name `AWS_DEFAULT_REGION`. It is kept after
    `AWS_REGION`, because the AWS CLI reads it and many CI setups set only
    that variable. URLs are path-style on every endpoint, also on AWS, which
    still accepts them. A bucket name with a dot then still matches the TLS
    certificate, and one URL form keeps the error text the same for every
    store. An endpoint with a user, a password, a query, or a fragment is
    rejected, and the error names the setting, never its value.
133. **Sink errors name the target.** A remote sink error shows the kind, the
    method, the endpoint with the bucket and object (never a query, so a SAS
    token never appears), the status with the provider code (S3 and Azure
    `<Code>`, GCS `error.errors[0].reason`), and one hint. Hints: a 404
    names the bucket to create, a 301 or `AuthorizationHeaderMalformed` asks
    for `[sink] region`, a 401 or 403 on the default AWS host says to set
    `[sink] endpoint` for MinIO, a 401 or 403 on another host says to check
    the access key and secret, a connection failure names the host and the
    setting the endpoint came from, and a TLS failure names the host. A 404
    with `NoSuchBucket` or `ContainerNotFound` is now an error on a read and
    a delete too. Before, it looked like a missing object.
134. **The sink check and the health line.** `Store::check` writes
    `check/<time>-<pid>.json`, reads it back and compares the bytes, lists
    `check/`, and deletes the object. After a failed write the other steps
    do not run and say so. The client timeouts bound each step. `reproit
    init --check` prints each step. In record mode the uploader thread runs
    the same check once before its next upload and prints one line, for
    example `reproit: sink S3 http://minio:9000/captures: write, read, list,
    delete ok`. The app never waits for it. Replay mode, off mode, and the
    `reproit run` supervisor do not run it.
135. **TLS roots built in (replaces decision 76).** The sink client adds the
    Mozilla roots from `webpki-root-certs` to the system roots
    (`tls_certs_merge` of reqwest 0.13). reqwest has no feature that bundles
    them, and its platform verifier fails on Linux when the system store is
    empty. If the client still cannot start, the SDK prints one line with
    the cause, once. The examples no longer need `ca-certificates`. Proof
    (the owner chose it over a temporary cloud bucket): a Linux build of the
    CLI in `node:22-bookworm-slim` with no `ca-certificates` package and no
    `/etc/ssl/certs` sent a request with fake keys to
    `https://s3.us-east-1.amazonaws.com` and got `403 InvalidAccessKeyId`
    with the endpoint hint, so the TLS handshake used the built-in roots. A
    request to `https://expired.badssl.com` failed with "certificate
    expired", so the roots verify. No object was uploaded to a public HTTPS
    store, because no account was used.
136. **One npm package per platform (replaces decision 105).**
    `@reproit/sdk` carries no native binary. Each of the seven platforms has
    `@reproit/sdk-<platform>` with only its addon and `reproit` CLI, and
    `os`, `cpu`, and on Linux `libc` fields. The main package lists them as
    `optionalDependencies` at its own exact version.
    `sdk-ts/scripts/stage-packages.mjs` makes the eight packages from
    `sdk-ts/native` and adds the `optionalDependencies` only to the staged
    copy, because a lockfile cannot record a version that is not published
    and `npm ci` then fails in the repository. `sdk-ts/package.json` is
    `private`, so only the staged package can be published.
    `src/platform.ts` looks in `native/` first (a source build), then in the
    platform package, resolved from the SDK's own location. A missing
    platform package gives one error that names it and says to run `npm
    install --include=optional`. npm 10.4 and later install only the gnu or
    musl package of the machine. npm 9.9 to 10.3 install both, and the SDK
    still picks the right one at run time (decision 106). Sizes: the main
    package is 37 KiB packed, each platform package 6.8 to 7.6 MiB packed,
    and an install puts 15.5 to 18.9 MiB in `node_modules/@reproit`, against
    51.8 MB packed and 121 MB unpacked before.
137. **A local registry tests the install (replaces the tarball of decision
    107).** `examples/registry/registry.sh` starts Verdaccio
    (`verdaccio/verdaccio:6`) on a host with a port that Docker picks, and
    publishes the eight packages. `@reproit/*` needs no login and never comes
    from npmjs. Every other package comes from npmjs. `examples/install-test.sh`
    installs `@reproit/sdk` from the registry on linux x64 and arm64 with
    glibc and musl, macOS arm64, and Windows x64, checks that only the
    matching platform package is installed, prints its size, and then
    records a failure and replays it with `npx reproit check`.
138. **A full disk never stops the app.** `Journal::create` made a sparse
    file and mapped it. A write through the mapping to a page with no disk
    block raises SIGBUS on a full disk. In Docker both example apps died
    with exit 135 at start with a full journal volume, and at the 12th
    request after the volume filled. Now the journal file gets its blocks
    when it is created: `posix_fallocate` on Linux (a file system without
    it keeps the sparse file), `F_PREALLOCATE` on macOS, and the file length
    on Windows, because NTFS allocates it. A journal on tmpfs now uses its
    full size in memory from the start. Decision 84 already bounds it by an
    eighth of the cgroup limit.
139. **Disk full: what stops and how it resumes.** When the journal cannot be
    created or a spool write fails, the SDK writes no journal and no spool,
    and prints one warning that names the directory and the cause. Failure
    and success captures still upload straight to the sink, because an
    upload does not use the disk. A capture that fails to upload in this
    time is dropped and counted. The ring of finished operations in memory
    goes on, so a failure capture keeps its prefix. Crash and wanted
    captures need the journal, so they stop until it exists. The wanted
    thread now runs in record mode in both SDKs, also without a journal.
    Every `DISK_RETRY` (30 seconds, or the shorter
    `REPROIT_WANTED_INTERVAL_MS` in tests) it creates a missing journal and
    writes one byte to the spool directory. When both work, it prints one
    resume line. The retry never runs on a request and never while the
    startup operation runs. A journal made late first gets the startup
    operation, redacted, so its crash captures replay. The Node.js SDK looks
    for a late journal once a second while it has none, on an unref'd timer.
    The supervisor tries its spool again before it uploads crash captures.
140. **Rust setup by `init`.** The rewrite changes paths and types, not
    program logic, so the SDK wrappers now use the names and shapes of the
    raw crates: `reproit::sqlx::query` returns `PgRow` with `get` and
    `try_get` by column name, `query_as::<_, T>` decodes with `serde`,
    `PgPoolOptions`, `postgres::PgRow`, and `rows_affected` exist,
    `reproit::redis` has `aio::MultiplexedConnection`,
    `get_multiplexed_async_connection`, `Cmd::arg(&mut self)`, and
    `query_async`, `reproit::http` has `Client::builder`, the method
    shortcuts, a `StatusCode` status, and async `bytes`, `text`, and
    `json`, and `reproit::crypto` has jsonwebtoken-shaped `encode` and
    `decode` and an `Argon2` with `hash_password` and `verify_password`. The
    earlier wrapper calls still work. Other choices:
    - `reproit::serve` takes a listener or an address and adds the layer
      itself. A layer inside another layer passes the request through, so an
      app that adds it too still works.
    - `reproit::net::TcpListener::bind` binds no socket in replay, where the
      sandbox denies it.
    - A task spawned outside an operation or during startup (a queue worker
      loop) is a background task of no operation (decision 17).
    - The ban list now holds the client, pool, row, and error types of
      `sqlx`, `redis`, `reqwest`, `jsonwebtoken`, and `argon2`, so the type
      rewrite also moves the method calls on them. A clippy span on a method
      name is skipped for that reason. A `~` before a replacement marks one
      with another signature: init reports it for a manual edit.
    - `init` works on a temporary copy. It adds the `reproit` dependency
      (the git repository, or `--sdk-path` for a path), `build.rs`,
      `clippy.toml`, `reproit::init!()` as the first statement of `main`, and
      `reproit::log::Layer` on the first `tracing_subscriber` registry. Then
      it runs `cargo clippy --message-format=json` for at most 8 passes and
      replaces each reported span. A banned name in a `use` item moves to its
      own `use` line. It then removes only the imports its edits made unused,
      runs `cargo fmt` when the project was formatted, and prints a unified
      diff. It applies the diff after a "y" answer or `--yes`. With
      `--dry-run`, without a terminal, or after "no", it changes nothing. A
      ban that is left is listed by file and line, and init exits non-zero.
      Bounds: 20,000 files, 4 MiB per source file, 256 MiB of cargo output,
      30 minutes per cargo run.
    - The plain app is `examples/todo-axum/without-reproit.patch`, applied
      to a copy by `examples/init-test.sh`, so the repository holds no second
      copy of the app. It uses raw `sqlx`, `redis`, `reqwest`,
      `jsonwebtoken`, and `argon2`, a spawned worker loop with no job
      envelope, and `tracing::error!` where the app had assertions, as a
      team without Repro It writes it.
    - Known limits: `PasswordHash::new` can fail on a masked hash, a masked
      JWT gets the default header, `serve` takes only a `Router`,
      `PgRow::get` takes only a column name, and `init` adds no job
      envelope, so jobs of a converted app are not their own operations.
141. **`compat.json` is the one list of supported libraries.** It lists, per
    SDK, each hooked library with the oldest and newest version that CI
    tests, the test, and whether it does I/O, and the known unhooked I/O
    libraries (which replace the lists in `init.rs`, with `mysql2` and
    `mongodb` added from decision 33). The CLI embeds it, and the CI matrix,
    the runner `scripts/compat.mjs`, and the README table read it. JSON,
    because Node.js reads it with no added dependency. A test fails when the
    README table differs from it.
    - **Tested range.** A version is in range from the oldest tested version
      up to the next breaking version after the newest (for 0.x, a minor
      version). The oldest is the oldest release that passed when tried,
      searched back to the previous major line.
    - **A Rust version is the copy the SDK links.** The app and the SDK
      share types (the axum `Router`, the tokio runtime, the reqwest client),
      and cargo uses one copy per compatible line. So the oldest Rust version
      is the SDK's own requirement, tested with `cargo update --precise`. A
      direct dependency in another line (sqlx 0.7) is a second copy that no
      wrapper records, so `--check` reports it out of range.
    - **`init --check`.** It reads only direct runtime dependencies (Cargo
      `[dependencies]` and target dependencies, npm `dependencies` and
      `optionalDependencies`). Path and linked packages are the app's own
      code. It prints hooked, out-of-range, and unhooked dependencies one per
      line, and the rest on one line. It exits 1 on an unhooked I/O
      dependency or a failed sink step, and 2 on a lockfile it does not read
      (pnpm, yarn, bun, npm lockfile version 1). An out-of-range version is
      a warning.
    - **The compat workflow.** `.github/workflows/compat.yml` builds its
      matrix from `compat.json` and runs `scripts/compat.mjs` per entry, also
      weekly, so a new release that breaks a hook shows. The tests start
      their own Postgres and Redis in Docker, so the workflow has no service
      containers. The runner fails when Docker is missing or a test is
      skipped. argon2, bcrypt, and `@prisma/adapter-pg` are not dev
      dependencies of the SDK, so their tests in `sdk-ts/test/compat` run
      only through the runner. Every entry passed locally (Node.js on macOS,
      Rust on the dgx). The workflow has not run on GitHub.
    - **Found.** Express 4 is not supported: the hook needs Express 5's
      router. pg before 8.0.3, redis 4, ioredis before 5.2.5, winston before
      3.10, and `@prisma/adapter-pg` before 6.6 failed. `--check` reports
      them out of range.
142. **`init` places the Node.js middleware right after the app is
    created.** The Express middleware reads the body as the HTTP parser
    pushes it. After `express.json()` the captured body is empty, and replay
    gives `incomplete`. The step 12 adoption trial put it there, because the
    README did not say where. `init` inserts `app.use(reproit.express())`
    or `await app.register(reproit.fastify)` after the only statement that
    creates the app (`express(`, `Fastify(`, or `fastify(`, also over several
    lines), and `import * as reproit from "@reproit/sdk"` after the register
    import. When it finds no such statement or more than one, it writes no
    middleware and prints the line to add. It never adds it twice. The
    README says to put it before any body parser.
143. **Library drift marks every capture of the process.** Each Node.js hook
    checks every function it replaces before it changes anything, and
    patches all or nothing of a library. On a mismatch it writes one
    warning with the library, its version, and the missing parts, for
    example `reproit: warning: pg 99.0.0 is not hooked: it has no
    Client.prototype.query. Captures are incomplete.` The SDK cannot see
    which operation calls an unpatched library, so every operation of the
    process (startup and crash captures too) is `incomplete` with that
    reason. Node.js built-ins (`http`, `https`, `fetch`, the clock,
    randomness) are not checked, because `engines` fixes the Node.js
    version. The Express error hook and the pino and winston hooks record no
    effect, and record and replay run the same hooks, so their drift only
    warns and captures stay complete. Express 4 gets that warning: its thrown
    errors become `http_500` without the error type.
144. **`reproit::http::Client::new()` takes no argument.** `init` rewrites
    `reqwest::Client::new()` to `reproit::http::Client::new()`, which took a
    `reqwest::Client`, so the converted app did not compile. It now has the
    shape of reqwest, and a configured client converts with
    `reproit::http::Client::from(inner)`.
145. **`init` writes no `[app] port`, and shows a commented `[sink]`.**
    Nothing reads `port` (replay uses no port), and trials 4 to 6 asked what
    it was for. The key is still accepted in an existing file. Captures
    without `[sink]` stay in `.reproit/captures/`, which a container loses,
    so the written file shows a commented `s3` sink with an `endpoint`
    line. `init --check` no longer lists the SDK itself as a dependency.
146. **Step 13 test harness.** `examples/acceptance.sh` takes
    `SHARED_SERVICES=1`: step 5 then unsets every service address and
    secret instead of stopping a services stack that other runs use. Replay
    still runs in its sandbox with no network. The retention test's
    lifecycle fixture is a `package.json`, because `init` now runs clippy on
    any `Cargo.toml` project, and a manifest with no source fails there. The
    Linux prebuild containers use host networking, because Docker on the
    x86_64 host cannot attach containers to its bridge network (a firewalld
    fault that needs root to fix). Containers on the Mac cannot reach a
    registry on another LAN host, so the registry for Mac containers runs on
    the Mac and is reached as `host.docker.internal`.
147. **Step 13 on the earlier acceptance items.** On the step 13 source:
    `acceptance.sh` passed for both examples, and their kept checks replayed
    on Linux and Windows as 3 `still_fails` and 7 `same` each. `seeded.sh`
    (containers and local), `finding-bugs.sh`, `retention-test.sh`,
    `sinks-test.sh`, `crash.sh` for both examples, `crash-k8s.sh` (kind on
    the dgx), `init-test.sh`, and the registry install test on six
    platforms passed. `cargo test --workspace` passed 216 tests, and the
    sdk-ts suite 38.
148. **Step 13 overhead.** Release builds against step 12 (`cbe622f`), in
    alternating blocks of 4 rounds of 4,000 requests at concurrency 8, with
    a load average of 10 to 48 from other work. CPU per request that record
    mode adds over off mode: Axum +7 us over step 12 (blocks +3, -3, +10,
    +18), Express -6 us (blocks -5, +8, -12, +3, -25, -5, one block with an
    89.9 ms off-mode p99 replaced by a rerun). Both pass the 25 us gate.
    Node.js p99 (reported): +0.01% in the 10-round run. Rust p99 gate: see
    the final measure below.
149. **Step 13 size.** Counted as in decision 74, record, engine, and the CLI
    were 11,500 lines after step 12 and are 14,614 after step 13 (record
    1,676, engine 7,183, CLI 5,755). The 13,482 counted before the trial 8
    fixes of decisions 165 to 171 grew by about 1,070 for keyed masks, the
    subject index, sealed captures, and fresh random values. The parts: the Rust `init` edit engine
    (`rust_edits.rs`, about 700), the coverage check (`coverage.rs`, about
    300), the redaction defaults and crypto digests of decisions 152 to 158
    (about 270), the sink rules (endpoint order, errors with hints,
    `Store::check`, the health line, built-in roots: about 250), disk full
    (journal allocation, stop and resume: about 235), the Node.js
    middleware in `init` (about 100), and the runtime sink warnings, triage
    sentence, and help text of decisions 159 and 162 (about 60). Each is a
    rule of "Adoption" or a blocker that an adoption trial found. No
    feature, limit, or test was removed to fit, and no trim pass ran in
    step 13. The owner kept the budget (decision 164), and step 14 is a
    readability pass.

    Decision 193 replaces the 11,500 budget with a hard ceiling of 21,000
    lines for record, engine, and the CLI, by the count of decision 192. The
    history below uses the older count, which stopped at the first
    `#[cfg(test)]` in a file.

    After the trial 9 blockers (decisions 174 to 176), record, engine, and
    the CLI are 16,804 lines (record 1,753, engine 9,282, CLI 5,769), and
    16,934 after decision 177 (engine 9,412), and 18,389 after decision
    178 (record 1,940, engine 9,985, CLI 6,464). Decision 178 added 1,455
    net. Its largest new parts (counted lines): `port --answer`
    (`cli/answer.rs` 309, `record/answer.rs` 123) and database answers
    (`seed.rs` from 579 to 739), the order of seeded turns (`turns.rs`
    268), the crash limit (`crash_limit.rs` 137, `journal/reporter.rs` 122,
    partly moved from `journal.rs`), and the file read scan
    (`file_reads.rs` 206). After decisions 179 to 181 they were 19,152
    (record 1,947, engine 10,632, CLI 6,573). At the end of step 13
    (decisions 182 to 189) they are 21,250 (record 1,952, engine 12,173,
    CLI 7,125), the Rust SDK 3,207, and `sdk-ts/src` 3,555. The largest new part is
    field rules inside JSON text (`redact/json_text.rs`, 371),
    then the card rule (`redact/pii/card.rs`, 268).
    The Rust SDK is 3,207 lines and `sdk-ts/src` 3,510. The
    engine grew by about 2,100: pattern masks (`redact/pii.rs` and its
    redactor, about 650), the sealed journal and sealed crash objects
    (`journal/seal.rs`, `frame.rs`, `sealed_crash.rs`, about 710), record
    sampling (`sample.rs`, about 360), and the rest for unrecorded env reads
    and seeded turn threads. The count leaves out a test module in its own
    `tests.rs` file, as decision 74 leaves out an inline `#[cfg(test)]`
    module. The Rust SDK is 3,088 lines and `sdk-ts/src` 3,464, within 4,000
    each. The budget is not raised. Step 14 brings the count back.
150. **Trial 7: the first adoption trial of step 13.** A fresh agent with no
    history ran the step 12 trial prompt against the step 13 packages from
    the local registry. Its report is
    `~/code/reproit-adoption-trial-step13-first/REPORT.md`, outside the
    repository. Setup,
    `init --check`, the sink errors, and every fault except a missing
    engine package worked. The verdict was "reject" for three blockers:
    captures from real traffic replayed as `diverged` or `incomplete` on
    the code that recorded them, credentials left the server with a normal
    configuration, and `keep` wrote a check with tokens. Decisions 151 to
    162 fix them and the concerns that had a cheap root-cause fix.
151. **Replay gives database rows their recorded column order.** A capture
    is canonical JSON, which sorts object keys, so a recorded row lost its
    column order. An app sees that order, for example in
    `JSON.stringify(row)` that it writes to a cache, so the cache call key
    did not match and replay fell back to seeded. The recorded `fields`
    array keeps the order. In replay the Node.js SDK orders the keys of
    each row object by the position of its column in `fields`, and a
    repeated name keeps its first position, as in `pg`. Digests, call keys,
    and the capture format do not change, so old captures get the fix too.
    Seeded replay and the Rust SDK need no change: seeded queries run live,
    and a `PgRow` gives columns only by name.
152. **`init --redact` adds to the defaults.** `--redact X` and the init
    prompt add rules to `$.email`, `$.password`, and `$.token`. In trial 7 a
    replacing list dropped `$.token`, and live JWTs were stored.
153. **Secret names are redacted by default.** A name is secret when it
    contains `password`, `passwd`, `secret`, `token`, `api_key`,
    `access_key`, `private_key`, `credential`, `session_id`, `signature`,
    `cvv`, or `cvc`, without regard to case, `-`, `_`, and `.`. The name
    `session` alone is secret, `sid` alone is too (decision 173), and a
    name that ends in `type` is not. The
    rule applies to JSON keys at any depth in bodies, job messages, and
    dependency results, to headers in both directions, to query
    parameters, and to form bodies. Under a JSON key only strings are
    masked, because an app computes with numbers. `[redact] headers` adds
    header names, and the last name of each `[redact] fields` path also
    applies to query parameters. A secret query parameter stays out of the
    call key, as a secret header does. Trial 7 found `password_hash`,
    `reset_token`, `x-access-token`, `x-session-id`, and `?access_token=`
    stored in clear.
154. **Field rules apply to every dependency result, and a signed token is
    a secret.** Field rules now reach crypto results such as JWT claims
    (clock, random, and environment results are the exceptions). The email
    in verified claims stayed raw in trial 7 when the token came from an
    earlier process. The output of a `*_sign` crypto call is masked
    everywhere, and in replay the app gets the recorded mask. A hash
    output is not masked, because a Rust `PasswordHashString` cannot hold
    a mask.
155. **JWT claims are digested after redaction.** `jwt_sign` hashed the
    claims with the real email in record and with its mask in replay, so
    unchanged code gave `diverged` at `jwt_sign`. The engine now digests
    the canonical JSON of the claims after it replaces a value under a
    rule name with the fixed word `redacted` and a known journal secret
    with its mask. A fixed word is used, because masks differ between
    processes. Replay reads the same `[redact]` rules from `reproit.toml`.
    Claims with nothing to replace keep their old digest. Both SDKs use it.
156. **The journal scan ignores ASCII case.** The rolling hash folds case,
    rule patterns compare without case, and known secrets compare exactly.
    Crypto records are always parsed, the name of a begin record (which can
    hold a query) is scrubbed, and a rule pattern is never removed when a
    secret is forgotten. Measured: about 31 ns more per journal record, or
    about 0.15 us per request.
157. **`keep` refuses values under secret names.** Besides values with the
    shape of an email, token, or key, `keep` refuses an unmasked value
    under a secret JSON key, header, or query parameter. An email at a
    reserved example domain (`example.com`, `.net`, `.org` and their
    subdomains, `.example`, `.test`, `.invalid`) is test data and allowed.
    The old rule compared only the end of the text, so `a@notexample.com`
    passed. Two example kept checks held a raw argon2 `password_hash` and
    were redacted again.
158. **A mask matches any string in compare.** A secret-named value that
    the app makes itself, such as a new session ID, is masked in the
    recording and real in replay. So a masked expected string matches any
    actual string, and unchanged code gives `same`. A change in a redacted
    response field is then not seen by compare. That is the price of not
    storing the value.
159. **Runtime sink warnings.** After the startup health line, the uploader
    prints one warning when an upload fails after its retries, with the
    sink error (host, bucket, operation, status, hint), and nothing more
    until the outage ends. When the sink takes a capture and the spool is
    empty, it prints one line with the number of spooled captures sent. A
    spool that evicts or refuses a capture for space prints one warning
    per outage. The code is in the engine uploader, so both SDKs behave the
    same. Trial 7 saw a spool fill the disk with no log line.
160. **A missing engine package never stops the app.** When
    `@reproit/sdk-<platform>` is not installed or does not load, the import
    still works, `register` prints one warning that names the package and
    `npm install --include=optional`, and the SDK stays off with no hooks,
    whatever `REPROIT_MODE` says. Replay mode still fails closed with exit
    70, and the `reproit` command stops with the same message.
161. **The Dockerfile puts `node_modules/.bin` on `PATH`.** npm does not put
    `reproit` on `PATH`, and `npx` in `CMD` does not pass `SIGTERM` to
    `reproit run` (`docker stop` gave exit 1 and the app got no signal). The
    README uses `ENV PATH=/app/node_modules/.bin:$PATH` with
    `CMD ["reproit", "run", ...]`, which stops with exit 143.
162. **Triage and help text.** A triage update prints a sentence, not a
    debug structure. Every CLI argument and flag has help text, and a test
    checks every `reproit <command> --flag` in the README against the help.
    `check --seeded` was already in the help. Kept as designed: a moved
    line starts a new triage group, because the error identity holds the
    line (decision 117).
163. **Trial 8: the adoption trial on the final step 13 source.** A fresh
    agent ran the same prompt against the packages built from the source
    with decisions 151 to 162. Its report is
    `~/code/reproit-adoption-trial-step13-second/REPORT.md`, outside the
    repository. It
    reached captures in MinIO, `check`, `keep`, and a passing CI run in a
    clean container. No secret from the environment, credential header,
    JWT, or configured field leaked, and the app stayed up through every
    sink and disk fault. The verdict was still "reject", for two blockers
    that change earlier decisions and are left to the owner:
    - **Values the app derives are uploaded.** A hash output is not masked
      (decision 154). A positional SQL parameter has no name, so a name
      rule does not reach a generated reset code in an `INSERT`. Random
      results are stored raw (decision 10), so anyone who can read the
      bucket can make the app's random tokens again.
    - **No deletion by person.** Masks use a random key per process
      (decision 9), so nothing maps a person to the captures that hold
      them, and a capture carries other users' requests in its prefix.
      Triaged captures never expire ("Storage"), also in an ignored group.
    Its concerns: a fix that reaches a new downstream call gives
    `diverged`, race replay worked on 1 of 3 captures, record mode costs
    about 0.33 ms of CPU per request in its app, a missing engine package
    stops `reproit run` (the SDK itself runs on), a `SIGKILL` of the
    supervisor exits 0. It also said the help omits `init --check`,
    `--dry-run`, `--yes`, and `check --seeded`. That did not reproduce:
    the built help lists all four.
164. **The owner's answer to the trial 8 blockers.** The owner decided:
    - A password hash is masked with a value that has the shape of a
      password hash. Verify is a hooked crypto call, so replay does not
      need the real hash (decision 165).
    - A positional SQL parameter takes its name from the column list of an
      `INSERT` or from `UPDATE ... SET col = $n`, and the name rules apply
      to it (decision 165).
    - Random results stay raw, because replay needs them (decision 10).
      The exposure is fixed instead: captures are sealed to a project
      public key (decision 166), and `keep` replaces random values with
      fresh ones before it writes a check (decision 167).
    - Masks are an HMAC with a secret key per deployment,
      `REPROIT_REDACT_KEY`. With no key, the SDK uses a random key per
      process and logs one warning. At upload, `subjects/<mask>` lists the
      captures that hold each masked identity, also through a prefix, and
      `reproit remove --subject <value>` deletes them and the index. An
      open triage item keeps its captures, an ignored or closed group
      expires after the normal retention, no capture lives longer than
      365 days, and an erasure request overrides triage (decision 168).
    - Decision 158 is revisited for stable keyed masks (decision 168).
    - The size budget stays at 11,500. Step 13 stops when trial 9 has no
      blocker, and step 14 is a pass for readability.
165. **Password hashes and positional parameters (replaces the last
    sentence of decision 154).**
    - The output of a `*_hash` crypto call is a secret, masked everywhere
      with its shape. A bcrypt mask keeps the version and cost, its salt
      is `redacted` and 13 hex digits of the HMAC, and its hash 30 more hex
      digits and a `.` that keeps the unused bits zero. An argon2 mask keeps
      the variant, version, and parameters, with a salt of `redacted` and
      10 HMAC bytes and a hash of 32 HMAC bytes in base64, so
      `PasswordHash::new` parses it. The salt prefix `redacted` tells a
      mask from a real hash, and masking a mask changes nothing. A hash
      mask is its own crypto digest in both SDKs, so a hooked verify
      replays with the recorded call key.
    - The Rust recorder parses every crypto journal record, as decision
      156 says. It parsed only environment records, so the live Rust
      journal held raw argon2 hashes and `jwt_sign` tokens.
    - A one-pass reader names positional parameters in `INSERT INTO t
      (a, b) VALUES ($1, $2)` (rows of single tokens) and in `a = $1`
      anywhere. It names nothing in SQL over 16 KiB or with a comment, a
      dollar quote, or an expression in a row. A field rule's last name
      masks a parameter of any type, and a secret name masks only a
      string. A database journal record whose text holds a rule name is
      parsed.
    - In replay, a recorded mask in a database parameter matches any live
      string, because the app can make the value itself from recorded
      randomness (a reset code from `Math.random`). The matcher takes a
      recorded call when the live call gives the recorded key after each
      masked parameter is set to its mask.
166. **Sealed captures.**
    - The SDK encrypts each capture to `[sink] public_key` before it
      writes or uploads it: every sink kind, the local `.reproit/` store,
      and the spool. The CLI opens captures with `REPROIT_PRIVATE_KEY` from
      the environment. Without the public key, record mode keeps the
      journal, writes and uploads nothing, and logs one warning. An invalid
      key turns record mode off. Both keys are checked at the boundary, and
      each error names its setting.
    - The format is age (`age-encryption.org/v1`) through the `age` crate
      with the hybrid ML-KEM-768 and X25519 recipient `age1pq1`. age is a
      specified format with Rust, Go, and JavaScript implementations, so an
      operator can open a capture with `age -d`, and no crypto code is
      ours. The cost is a public key of about 2,000 characters and about
      1.8 KB more per capture.
    - `reproit init` makes the key pair when the config has none, writes
      the public key under `[sink]`, and prints the private key once as an
      `export` line. It never writes the private key to a file. `init
      --check` adds a sealed write and, with the private key, an unseal.
    - Readable without the key: object names, triage items, wanted
      requests, check objects, subject index names, object sizes and
      times, and the object name and subject masks at the start of a spool
      file. Kept checks stay plain JSON, so CI needs no key.
    - Commands that read capture content (list, check, debug, diff, keep,
      triage, prune, mcp, remove) read the key at the first capture they
      open. A capture that does not open stops the command with one error,
      fail closed. Deleting a capture needs the key when it names other
      subjects. Without the key, only bucket tools can delete it.
    - `keep` accepts every value that the redactor masked, also a hash mask
      that keeps its shape. It refused them before.
167. **Kept checks get fresh random values.**
    - `keep` gives each recorded random result new bytes of the same length
      from the OS random source. Where the old value appears in the
      capture as hex or as a version 4 UUID, it writes the new form there
      too and recomputes call keys and body digests. A value shorter than
      8 bytes is replaced only in its own result, because shorter text can
      match other text by chance. Keep stores the new values only when one
      more replay gives the same verdict, strict for a strict check and
      seeded for a seeded one. A check with no random values does not
      change.
    - When fresh values change the verdict, delta debugging finds the
      smallest set of random values that changes it, within the replays
      that the minimizer left of its 256. Keep refuses and prints each as
      its operation, effect number, call, and verdict change, for example
      `POST /login effect 6: random 8 bytes from Math.random: still_fails
      -> fixed`.
    - `Call::Random` has an optional `api` field (`Math.random`,
      `crypto.randomUUID`, `reproit::uuid::new_v4`, and others) so the
      refusal names the function. The call key does not change, and old
      captures still load.
168. **Stable keyed masks, the subject index, erasure, and expiry.**
    - Masks are HMAC-SHA256 with the SHA-256 of `REPROIT_REDACT_KEY`, a
      secret of 32 or more bytes from the environment. No key comes from
      configuration or the repository. Without it, or with a shorter
      value, each process uses a random key and record mode prints one
      warning. Replay and `check` read the same variable. A capture stores
      `mask_key`, a 16-hex ID made from the key and a fixed label, never
      the key. An email is trimmed and lowercased before masking. A reader
      of the bucket has no key, so decision 9 holds for that reader.
    - Only values that a `[redact] fields` rule masks are subjects, because
      a token does not name a person. A capture lists the masks of its
      subjects from all its operations, the prefix included. Before the
      capture, the uploader writes one empty object
      `subjects/<hex>/<id>.json` per subject: one object per capture,
      because two processes cannot append to one object without losing an
      ID. There is no index without a deployment key, and a capture with
      more than 4,096 subjects is refused.
    - `reproit remove --subject <value>` masks the value with the key and
      deletes every listed capture in `captures/` and `triaged/`, each kept
      check whose text holds the mask, and the index objects. Erasure
      overrides triage. It refuses more than 100,000 captures before it
      deletes anything, and `--dry-run` only lists. A capture made with no
      key or another key, and kept checks in git history, are not found.
    - Only an open triage group holds its failures in `triaged/`. A fixed
      or ignored group moves them back to `captures/`, where retention
      applies. An unknown state counts as open. `[sink] retention_days` is
      at most 365, `prune` deletes any capture older than 365 days, and the
      bucket rules expire `triaged/` and `subjects/` after 365 days from
      the last move, because a bucket rule cannot read a triage state.
    - Decision 158 revisited: when a capture's `mask_key` equals the key
      that replay has, compare masks the replayed string and compares the
      masks exactly. Replay returns the recorded random values, so a token
      that the app makes gets the same mask. Without the same key, a mask
      still matches any string.
169. **A missing engine package does not stop `reproit run` (changes
    decision 160 for `run`).** When the npm command `reproit` cannot find
    the CLI and the command is `reproit run -- COMMAND`, it prints the
    warning of decision 160 and starts COMMAND with no supervisor, passing
    stdin, stdout, stderr, and the exit code through. Other commands still
    stop with the message and exit 1. Trial 8 found that the container did
    not start.
170. **The npm launcher exits with 128 + N.** When signal N ends its child,
    the launcher exits with 128 + N, as the supervisor does (decision 67).
    It raised the signal on itself before, and as PID 1 in a container the
    kernel ignores that, so a `SIGKILL` of the supervisor gave exit 0 and
    `restart: on-failure` did not restart. It passes on `TERM`, `USR2`, and
    `ALRM`, and `INT`, `HUP`, and `QUIT` only as PID 1, because a terminal
    sends those to the whole process group.
171. **The app does not outlive the supervisor on Linux.** The supervisor
    starts the child with `PR_SET_PDEATHSIG` set to `SIGKILL`, and the
    child checks its parent after that call. The journal keeps the
    operations unfinished, so the next start reports them when the journal
    directory is kept. macOS has no such signal, so there the app can run
    on after a `SIGKILL` of the supervisor.
172. **Trial 9 and the last Axum p99 gate of step 13.** A fresh agent with
    no history ran the same trial prompt against the packages from the
    local registry. Its report is `~/code/reproit-adoption-trial/REPORT.md`,
    outside the repository. It reached sealed captures in MinIO, `check`,
    `keep`, and a passing local CI run, and every fault left the app
    serving. No planted secret left the server. The verdict was "reject"
    for three blockers. Step 13 does not fix them, because the owner said
    to stop after trial 9:
    - Fix proof: a crash fix that reaches new I/O replays as
      `different_failure` or `diverged`, and a seeded race diverges on
      `clock wall` on the code that recorded it. An unrecorded environment
      read returns `undefined` instead of diverging, and the messages do
      not name the unrecorded call.
    - Cost: 40 to 45% lower peak throughput on a cached route at
      saturation, and about 2.5 times the CPU at a fixed rate, with no
      sampling. The reference benchmark measures p99 at concurrency 8,
      not throughput at saturation.
    - Personal data on disk: the journal is plain JSON, and free text, a
      URL-encoded email, and fields with no rule are in clear there. In
      the sink, a URL-encoded email, an SSN in free text, and fields with
      no rule leak.

    Its concerns include a SIGSEGV with no capture, crash captures with no
    limit, kept checks that `remove --subject` deletes, a seeded replay
    that does not seed an existing row, the toml `endpoint` that overrides
    `AWS_ENDPOINT_URL_S3`, and the `subjects/` index that outlives its
    captures. The Axum p99 gate on the final source, with other load on
    the machine, gave a median p99 of 9.53 ms off and 9.20 ms record
    (-3.5%, target 5%), and a median CPU of 370 and 545 us per request.
    Round p99 swung from 6.7 to 14.3 ms in both modes. These blockers are
    the input to the next owner decision.
173. **The earlier acceptance scripts on the final source.** The rerun of
    `acceptance.sh` after the trial 8 fixes failed on both apps, with
    faults that no earlier run showed. Each is fixed with a regression test:
    - An environment value replaced an equal table name in the column
      origins of a database result (the bucket and the table are both
      `attachments`), so seeded replay found no table. A database result
      now keeps its `origins` and `fields`: they are schema, not data.
    - `keep` with fresh random values (decision 167) refused the login
      success. The session UUID is in the JWT claims, which a capture
      stores only as a digest, so a fresh UUID changed the `jwt_sign`
      input. `sid`, the session claim of a JWT, is now a secret name, like
      `session`, so its value is not in the digest.
    - A secret equal to a random result of the same capture (the session
      UUID) stays raw. Its mask in the cache key did not match the raw
      value that replay gives, so strict replay diverged and every check
      fell back to seeded replay. `keep` gives it a fresh value. When the
      shrink drops the call that drew it, `keep` puts a mask in its place,
      which only has to match itself, and replays once more.
    - `keep` gives fresh values before it shrinks, while every random
      call is in the capture.
    - Seeded replay seeded a row that an `INSERT ... RETURNING` of the
      capture made, so the replayed insert made the next ID (475 for 474)
      and the login signed a token for that user. Such a row is no longer
      seeded. Its sequence is set so the replayed insert gets the recorded
      ID (Node.js gives a `bigint` as a string), and a read by a column of
      the insert finds the row.

    The example kept checks are written again by `acceptance.sh`, so they
    hold no raw `sid`. Captures recorded before this change with a `sid`
    claim have another `jwt_sign` digest and do not replay, which is
    acceptable before the first release. The Axum p99 gate on the final
    source gave a median p99 of 9.94 ms off and 10.38 ms record (+4.4%,
    target 5%), and 365 and 530 us CPU per request, with a load average
    near 9 from other work. The trial 9 blockers stay for the next owner
    decision.
174. **Unrecorded env reads diverge, seeded turns keep off the libuv pool,
    and a divergence names its operation (changes decision 35 for env
    reads).** Trial 9 found two replay faults. Each is fixed with a
    regression test:
    - An env read with no recording answered "not present". A fix that read
      `PAYMENTS_URL` then failed with `different_failure`, and the message
      did not name the new read. Now it stops replay with
      `diverged: env PAYMENTS_URL`, like any call with no recording (rule
      6). Node.js reads variables for the terminal (`FORCE_COLOR` when it
      prints), and `reproit debug` runs the app on one. So in replay, a read
      whose first frame outside the SDK is in Node.js itself reads the
      minimal replay environment and is not matched. A timer with no
      recording still never fires.
    - Seeded replay of the trial race diverged on the code that recorded
      it. Each turn wait (decision 104) ran on a thread of the libuv pool.
      The pool has four threads, and the wait for the next operation holds
      one. Three waiting operations took the rest, so the operation they
      waited for could not ask for its turn, and each wait stalled. Turn
      waits and the wait for the next operation now run on their own
      threads, at most one for each operation that runs.
    - The trial's `clock wall` came from a prefix signup. The trial build
      seeded the rows of the capture's own inserts, so the replayed insert
      failed and its error log read the clock. Decision 173 fixed the rows.
      A divergence in an operation other than the target now names that
      operation, for example `h0 (POST /signup): clock wall`. The
      TypeScript SDK names calls with the engine's summary.

    The owner did not answer the trial 9 blockers in this session, so
    decisions 174 to 176 take the choices that fit the design: rule 6 stays
    (replay never runs a live call), sampling bounds the cost, and the
    journal is sealed. The owner can reverse each one.
175. **`[record] sample` bounds the cost of record mode (changes the prefix
    rule of "Capture").** Trial 9 found 40 to 45% lower peak throughput with
    no way to lower it. `[record] sample`, 0.0 to 1.0 with a default of 1.0,
    sets the part of inbound HTTP requests that record in full. A value
    outside that range, NaN included, turns record mode off with the
    reason. The SDK decides once, when the request starts and before any
    hook runs, by the route template, or the method and path without the
    query in Express. A request that is not sampled runs its hooks as in off
    mode. It writes only a begin record with its ID, its method, and
    `"unsampled": true`, and an end record with its status. A crash during
    it still gives a crash capture.
    - A failure is always captured. A 5xx, an error, a panic, an error log,
      or `fail()` in a request that was not sampled gives a capture with no
      prefix and no calls, `incomplete` with the reason that the request was
      not sampled. It has its own slot in the rate limit.
    - The failure boosts its route. Every request on that route records in
      full until a failure there is captured in full, for at most
      `SAMPLE_BOOST` (10 minutes), on at most `BOOSTED_ROUTES` (64) routes.
      So the next failure is a capture that replays.
    - Startup, jobs, and cron always record. A task under a request that was
      not sampled is not sampled either. There is no environment override.

    At saturation (concurrency 32, 5 rounds, load average 9 to 15),
    todo-express gave 5,689 requests/s off, 3,602 at 1.0, 5,184 at 0.1, and
    5,209 at 0.0, at 303, 501, 366, and 331 us CPU per request. todo-axum
    gave 3,229, 3,068, 3,145, and 3,185 requests/s, at 351, 538, 396, and
    366 us. The cost that stays at 0.0 is the two journal records and the
    request context that crash and failure capture need. The recommended
    value for a busy service is 0.1.
176. **Personal data by pattern, and a sealed journal.** Trial 9 found the
    journal in plain JSON, and a URL-encoded email, an SSN in free text, and
    fields with no rule in clear in the journal and the sink. Four changes
    close it:
    - Redaction masks emails (also `%40` forms), phone numbers (E.164 and
      North American forms), and SSNs by their shape, in free text and in
      URL-decoded values, in captures and in journal records. A phone number
      and an SSN are masked in one normal form, so each form of one value
      has one mask, and each mask is a subject in the index. Dates, times,
      UUIDs, prices, versions, and file names such as `icon@2x.png` are not
      masked. A record with no `@` and no digit run costs 12 ns to 290 ns,
      and the capture pass adds 0.8 us with no personal data and 4.7 us with
      three values. `card_number` is a secret name. `card_last4` stays in
      clear: PCI DSS allows the last four digits, and a value of four
      characters would be replaced in unrelated text everywhere. A name or a
      street address has no shape, so it needs a `[redact] fields` rule.
    - Each journal record is sealed with AES-256-GCM. The key is made by
      `reproit run` (or by the process when it has no supervisor), given to
      the app in `REPROIT_JOURNAL_KEY`, and never written to disk. The record
      key is the HMAC-SHA256 of a salt in the header, so two journals never
      share one, and the nonce is a counter under the writer lock. A record
      is sealed outside the mapping, so plain JSON never reaches a page that
      the kernel writes. The Node.js SDK sends each record to the engine in
      one addon call, because sealing in JavaScript cost more than the call.
      This replaces the shared memory writer of decision 82. `want` opens
      the journal with the key of the process.
    - With `[sink] public_key`, the header also holds the record key, sealed
      to that key with the same age sealing as captures. So a crash with no
      supervisor, or a kill of the whole container, still gives a capture at
      the next start, as before this decision. That start has a new key. It
      reads the frames, which stay in clear, and finds each unfinished
      operation (no task, and only the ones that a fatal error names when
      there is one). For each one it uploads one sealed crash object: the
      sealed records of the startup, of the operation, and of the newest
      ended operations that fit in `CAPTURE_BYTES`, with the sealed record
      key and the subject masks. The uploader seals the object again, as any
      capture, and the subject index names it. Then it deletes the journal.
      Every CLI reader opens the object with `REPROIT_PRIVATE_KEY`, opens the
      record key and the records, and makes the crash capture as the
      supervisor does, as `crashed` (`unknown`). The private key never
      reaches the server. Without `public_key`, no one can open such a
      journal: the next start prints one line and deletes it.
    - The clear frame of a record is its kind (one of six fixed values), its
      operation token, and its subject masks. It is the associated data of
      the seal, so a changed frame does not open. No frame holds personal
      data. A token is an operation ID that the SDK makes from counters
      (`startup`, `h12`, `h12/t3`, `h12/j1`). Any other ID (a job ID from a
      queue message) becomes a keyed digest of 16 hex digits. A mask is an
      HMAC that the subject index already stores in clear. The unsampled
      flag of decision 175 stays in the sealed begin record. The CLI reads
      it when it opens a sealed crash object, and marks the capture
      incomplete because the request was not sampled, as the supervisor
      does.

    Cost per record, sealed and framed (M1 Ultra, best of 7): 155 to 167 ns
    for 221 bytes, 274 to 278 ns for 1 KiB, and about 2.4 us for 10 KiB. The
    plain journal before this decision wrote 221 bytes in 44 ns. In Node.js a
    database record cost 475 ns (570 ns before this decision) and a plain end
    record 163 ns (34 ns before). `crates/engine/src/buffer.rs` is 1,254
    lines, above the 1,000-line file limit. Step 14 splits it.
177. **Trial 10, and the step 13 stop.** A fresh agent ran the trial prompt
    against the source after decisions 174 to 176, with the packages from
    the local registry (report in the trial directory, `REPORT.md`). It built
    an Express orders service with Postgres, Redis, and a card processor,
    reached captures in MinIO, `check`, `keep`, and a CI run, and rejected
    adoption for now. The three trial 9 blockers did not come back: the
    journal copy held no planted value, the env fix proof did not recur, and
    throughput became a concern, not a blocker. It found three new blockers:
    - **A card number in clear.** No shape found a card number, and `keep`
      wrote one to a kept check. Fixed: redaction masks a card number by its
      shape (13 to 19 digits, bare or grouped with one space or `-`, a card
      brand prefix, a valid Luhn digit), and `keep` refuses one, also as a
      JSON number. No brand starts with `1`, so a timestamp does not match.
      The journal prefilter looks at every fourth byte for a digit run: a
      189-byte record with digits went from 56 ns to 120 ns, and a 10 KB
      record from 6.8 us to 9.0 us (M1 Ultra, release).
    - **A `$.name` rule broke replay.** A field rule matches a dependency
      result by its last name, and the `fields` metadata of a `pg` result
      has `name` keys. So the rule masked the column names `name`,
      `price_cents`, and `stock`, and the scrub put those masks in place of
      the keys in a cached JSON value. Replay of the unchanged app gave
      `diverged`. Fixed: the field rules skip the column metadata, as the
      scrub already did (decision 173). Regression test:
      `a_field_rule_leaves_column_names_and_cached_json_keys`.
    - **A fix that adds a downstream call is not proven.** Both planted
      fixes reached a new HTTP call (the payment), so `check` gave
      `diverged` and never `fixed`. This is the known limit of replay rule
      6 ("Known limits"), not a defect. Lifting it needs a product choice
      (for example recorded HTTP stubs in seeded replay, or a `diverged`
      that fails `check` by default). It is open for the owner. The
      existing route is `reproit port <id> --file`, which can add a recorded
      answer for each new call and stores the diff for review. On the trial
      app, bug 1 with its fix gave `incomplete (seeded)` at a new `regions`
      query, then needed a payment answer, so a port needs two calls in
      their exact form, written by hand. A usable route (`port --answer` for
      the call where replay stopped) needs the divergence as a structured
      call (`serve.rs` sends only its text) and a rule for an answer to a
      database call in seeded replay. That is new scope, above the budget.

    Concerns it raised, not changed in step 13: CPU in record mode on a
    route with five dependency calls (+16% at `sample = 0.0`, +39% at 0.1,
    against the README figures from one call), file reads that are not
    recorded and that `init --check` does not name, `subjects/` objects that
    live 365 days, triage groups that move with a line number, crash
    captures with no rate limit, a missing "sent N spooled captures" line,
    two warnings for a missing native package, and a spool message while
    the disk is full. The same run also fixed two acceptance faults: an
    address under a reserved test domain (`todo@example.test`, the app's own
    sender) is no longer masked, as `keep` already allowed it, and the
    acceptance leak check now expects the email masked and a token-shaped
    value refused.

    The owner said to stop after the trial 9 blockers pass, and not to raise
    the size budget. They pass. Trial 10 did not end with no blocker, so that
    acceptance item of step 13 is not met: blocker 3 needs the owner, and
    blockers 1 and 2 are fixed but not yet run through a fresh trial. Step
    14 is the readability pass.
178. **Prove a fix that adds a call, and the other trial 10 concerns
    (owner's decision).** Trial 10 could not prove a fix that reached a new
    call, and `check` printed `ok` for `diverged`. The owner decided:
    - `check` always fails on `diverged`, whatever `[check] block` says. An
      unproven result must never pass. `incomplete` also proves nothing, so
      `check` always fails on it too. `unsupported` does not block.
    - The replay server keeps each unrecorded call as data: its operation,
      the full call, and the reason text. The diverged end of a replay
      carries it. A prefix operation ran before the target, so its call
      comes first. `check`, `keep`, and `port` name the call kind, target,
      and `call_key`, and print `reproit port <id> --answer <call_key>
      <file>`. In `port`, the printed command repeats the given flags and
      adds only the next answer.
    - The answer file holds the result as a capture stores it, `{"ok": ...}`
      or `{"error": ...}`, at most 1 MiB. An http answer has a status from
      100 to 599, headers, and a body that can be sent again. An env answer
      is `{"value": "<text>"}`, or the error `not_present` or `not_unicode`.
      A database read where seeded replay stopped as `incomplete` takes
      `{"ok": {"rows": [...]}}`, rows of that table by column name. Each row
      must use the recorded columns and hold the primary key, and some row
      must have the key that the query asks for. The rows become seed rows.
      Strict replay never serves them. Each other kind is refused, and the
      error names the kind: a write runs live against the seed, a cache key
      that the capture never read is empty in seeded replay, and crypto,
      clock, random, timer, and spawn calls are computed or matched by
      order.
    - `port` refuses a call key that is not valid, a key given twice, a key
      that the capture records, a row with the key of a row that the
      capture read, made, or answered (primary or unique key), and an
      answer that replay never asked for. At each stop that an answer
      fills, it adds the answer as the next effect of that operation, marks
      it `answered`, and replays again: at most one replay more than there
      are answers. It does not keep a check that ends `incomplete`.
    - Every verdict lists the answered calls, for example `fixed (2
      answered calls: database SELECT shipping_cents FROM regions WHERE
      code = $1, POST payments.test/charge)`. JSON output adds `answered`
      and `stopped_at`.
    - Tests (`crates/cli/tests/answer.rs`): no answer gives `diverged` and
      `check` exits 1, the printed answer gives `fixed` and names the call,
      a wrong-kind answer is refused, an answer never replaces a recorded
      call, and the trial 10 `regions` read takes rows, then the payment
      answer, then gives `fixed`.

    The other trial 10 concerns:
    - **Triage groups.** The group key is the error type, the file of the
      first app frame, its function, and the route. The line is shown, but
      it is not in the key, so a moved line keeps the group, and compare
      gives `still_fails` for it. This replaces "kept as designed" in
      decisions 117 and 162. `ErrorIdentity` has a `function` field, not
      written when empty. The Node.js SDK reads it from the V8 frame. The
      Rust SDK reads it from a backtrace at the site, for at most 1,024
      sites. Compare uses the function only when both sides have one. A
      crash with no fatal error is `crashed:<kind>`, and `unknown` is a
      kind, so no group reads `crashed at : `. A triage item under the old
      key (with the line) still applies to the group of its newest capture,
      and `prune` holds a capture when its old or new key is open.
    - **Crash captures.** They get the failure limit: one per group per
      minute. `reproit run` restarts with its app under `restart:
      on-failure`, so a limit in memory does not hold across a crash loop.
      The limit is in `crash-limit.json` in the journal directory, which
      the supervisor and the next start both read. It holds at most 1,024
      groups and 64 KiB, and the lock waits at most 500 ms. A damaged,
      oversized, or locked file counts as empty, and the reporter keeps its
      groups in memory, so a crash is always reported once.
    - **File reads.** `init --check` scans the app source outside test code
      for file reads: the `fs` and `fs/promises` read calls and their
      imports in Node.js, `fs::read*` and `File::open` in Rust. Each read
      gives one warning with the file and line. It does not fail the check,
      because a file that ships with the app reads the same in replay. The
      scan reads at most 5,000 files of at most 1 MiB, and lists 50 reads.
    - **Log lines.** The app and `reproit run` share one spool, so the
      process that sends spooled captures prints the end line with the
      count, also when it saw no outage. When the spool cannot take a
      failed capture, the outage warning says that captures are dropped.
      With no platform package, only the app warns. The supervisor no
      longer repeats the `public_key` and `REPROIT_REDACT_KEY` warnings of
      its app.
    - **Seeded runs learn the database order of a race (changes decision
      104).** In the compat matrix on the DGX, the sdk-ts test "seeded
      replay of a recorded race still fails" gave `fixed (seeded, all 20
      runs)` in 2 of 3 runs, also with ioredis 5.2.5, so the library
      version was not the cause. The capture held the race: the results of
      the takes give the database order. But `at_us` is when the app got
      the reply, not when the database ran the call. In one capture the
      database took the stock for h2, h1, h3, then the target (results 2,
      1, 0, -1). The reply to h1 came 11 ms late. The gate ran the takes in
      `at_us` order, so the target took the stock from 1 to 0 in every run.
      Under load a backend can stop between its commit and its reply, so no
      time that the client records gives the database order. Now the first
      run uses the `at_us` order (`crates/engine/src/turns.rs`). After each
      run, equal calls (the same SQL and parameters, or the same cache
      command) change places among their operations, so each place goes to
      an operation whose recorded result is the live result there. A call
      whose live result still differs moves one step, nearest first. A call
      moves only before a call that was not done when it was sent, and each
      operation keeps its own order, so each order could have occurred. A
      changed call, server fields, masks, and answered reads are not
      compared or ordered. Bounds: 64 moves per run, 64 positions, groups
      of 256 calls. On the DGX the test then passed 20 of 20 runs. On 4 of
      those captures the earlier CLI gave `fixed`, and the new CLI gave
      `still_fails` in seeded run 2. The race fixture now makes its first
      four orders read before any takes in record mode, because on a loaded
      host fewer than four orders sometimes took the stock and the
      recording held no race.
    - **Record cost per call.** The README gives the CPU of record mode per
      dependency call, from `BENCH_ROUTE=/health` and `/todos` (M1 Ultra, 8
      concurrent requests): at `sample = 1.0`, 65 to 76 us per call in the
      Axum app and 31 to 42 us in the Express app, and about 5 to 7 us at
      0.1 and 0.0. The README said a request at 0.0 costs 15 to 30 us. The
      fixed part is 2 us (Axum) and 28 us (Express), plus about 5 to 7 us
      per call.
179. **Trial 11: card numbers in every form.** Trial 11 found card numbers
    in clear in three forms, and a `port` with no review list. These changes
    close this:
    - **One card rule (owner's decision, replaces the brand rule of
      decision 177).** A card is any run of 13 to 19 digits that passes the
      Luhn check, in a string or a JSON number. The brand is not checked. A
      run is maximal: digits, with one space, `.`, or `-` only between two
      digits, in any mix and in any groups. So `4111.1111.1111.1111`,
      Maestro `6759649826438453`, and `4111 1111-1111.1111` match. A `-`
      before the run and a separator after it are not part of it. One
      condition was added to the owner's rule: a run that touches an ASCII
      letter or `_` is part of a word (a hex digest, a mask, a call key) and
      does not match. Without it, masking a mask changes it again, and
      `keep` refuses every capture for its call keys. So
      `x4111111111111111` stays raw. A word of digits joined to a card by
      one space makes one longer run (`qty 1 4111 1111 1111 1111`), which
      counts as a whole. About 1 in 10 runs of this length that are not
      cards passes the Luhn check, such as microsecond timestamps and
      19-digit IDs, and redaction masks them. A masked ID only changes the
      capture, but a card in clear is a PCI DSS breach.
    - **A card can be a JSON number.** Redaction replaces it with the mask
      of its digits, as a string, in captures and in journal records. So it
      gets the same mask as the card as text. A JSON number is a card when
      it is not negative and its value is a whole number of 13 to 19 digits
      that pass the Luhn check. `serde_json` holds each integer up to 19
      digits exactly. A number with a fraction or an exponent is read as an
      f64, whose digits above 2^53 can differ from the digits the sender
      wrote. The journal prefilter also finds `4111111111111111.0` and
      `4.111111111111111e15` in raw JSON. A journal record where a known
      secret is all digits is always parsed, because a mask inside the
      bytes of a JSON number is not valid JSON. JavaScript changes the last
      digits of a number above 2^53. So a Node.js app that holds a 17 to 19
      digit card as a number writes other digits, and those can stay in
      clear. The README tells users to keep cards as strings.
    - **Recorder fields are never read.** A time of 13 digits or more
      passes the Luhn check 1 time in 10. The journal does not read `t`,
      `id`, `status`, and `at_us` of an end, fatal, or incomplete record,
      because a mask in `at_us` breaks the record. `keep` and `port` share
      one scan (`keep::findings`), which fails closed. It does not read the
      capture ID, the capture time, spans, effect times, call keys,
      subjects, `mask_key`, `crash`, and clock and random results. A clock
      result in a committed example check passed the Luhn check. Capture
      redaction already skipped these fields.
    - **A masked number matches the same live number in replay.** The card
      rule masks a millisecond time 1 time in 10, also when it is a JSON
      number, and the mask is a string. In replay the app gets the recorded
      clock and gives the same number. So compare reported `changed`
      (`$.now: "redacted-..." became 1796315793713`), and an outbound
      request diverged. One rule in `redact::mask_match` now reads a live
      value against a recorded mask for compare, the call matcher, and
      seeded replay. A live string is read as it is. A live number is read
      as its card digits, and a number that is not a card, a bool, or null
      never matches. With the key that made the masks (decision 168), the
      mask of the live value must be the recorded mask, so a different
      time is `changed`. Without the key, a mask matches any string or card
      number (decision 158). The type change from number to string is part
      of redaction, so it is not a difference. A recorded mask in a JSON
      body of an outbound request now matches as a database parameter does
      (decision 165): any live value that the rule accepts at its place,
      while every other value must give the recorded call key. The work
      stops at 128 levels. Tests:
      `a_masked_time_from_a_json_number_is_not_a_change`,
      `a_masked_time_matches_in_parameters_arguments_and_request_bodies`,
      three tests in `redact/mask_match.rs`, and the sdk-ts test "a masked
      time that was a JSON number replays as the same value". That test
      sends the fixed time 1796315793713 as a number and as text to an
      upstream and in the response. It gives `same` and `still_fails`, then
      `fixed` after the fix, and `changed` at `$.at` for the time
      1796315793721. Before this change it gave `diverged`. The sdk-ts
      test "fastify: record, then replay each capture", which failed once
      on this, passed 10 of 10 runs.
    - **Keep masks the new expected outcome.** Keep of a `fixed` failure
      or a `changed` success stored the raw replayed outcome. A time from
      the recorded clock that passes the Luhn check then made keep refuse
      it as a card number. Keep now masks the new outcome, and the outcome
      of a wanted request, as record masks the expected outcome of a
      capture (`Redactor::redact_outcome`). It does this before the replays
      of fresh values and before the scan. It uses the redactor of compare
      (`buffer::rules_redactor`). When that redactor has the key that made
      the capture's masks (`compare::masker`), the new masks are the masks
      of record, their subjects join the index, and `check` compares them
      exactly. Without that key, for example in CI with no
      `REPROIT_REDACT_KEY`, a new mask comes from a key of that process
      only. Keep then removes `mask_key`, so each mask of the kept check
      matches any string or card number (decision 158). The check passes,
      a change in an unmasked value is found, and a change in a masked
      value is not. When the outcome needs no new mask, `mask_key` stays.
      A card number that the app writes into the new outcome is masked
      before the scan, so it is never stored in clear, and the scan has
      nothing to refuse. The scan still runs for what redaction does not
      mask. Tests: `a_new_outcome_gets_the_masks_of_record`,
      `a_new_expected_outcome_is_masked_before_the_scan`, and the sdk-ts
      stamp test. That test keeps the `fixed` failure without the key and
      the `changed` success with it, then gives `fixed`, `same`, and
      `changed` for the old time.
    - **Prefilter.** The prefilter reads every fourth byte, plus the byte
      after a separator, `e`, or a sign. It reads a run of digits and
      separators only from a digit, and goes on 4 bytes after the end of
      the run. A test checks at each offset, and on 20,000 seeded random
      texts, that it finds every card that the rule finds. `has_any` on a
      189-byte record went from 117 to 118 ns to 125 to 129 ns. On a 10 KB
      record it went from 9.05 to 9.23 us to 8.9 to 9.1 us (M1 Ultra,
      release, best of 7, load 8 to 19).
    - **`port` reviews what it writes.** `port` already wrote through the
      scan of `keep`. Now it also prints the stored fields that `keep`
      prints, and its JSON output has `fields`. The `--answer` help names
      the database read where seeded replay stopped. Tests:
      `trial_10_card_numbers_are_found_by_shape`,
      `trial_11_dotted_cards_and_more_brands_are_found`,
      `trial_11_a_card_as_a_json_number_is_found`,
      `the_luhn_rule_masks_cards_in_the_capture`,
      `the_luhn_rule_masks_cards_in_the_journal`,
      `the_prefilter_finds_each_card_at_each_offset`,
      `every_card_form_is_refused`,
      `times_and_ids_of_the_recorder_are_not_scanned`, and
      `a_port_refuses_card_numbers_and_lists_the_stored_fields`. They cover
      the three trial 11 forms, the 19-digit Maestro `6759649826438453003`,
      mixed separators, and raw `6759649826438454` (fails Luhn), 12 digits,
      and 20 digits.
180. **Trial 11: field rules apply inside JSON text, and an unproven seeded
    run names where it left the recording.** Trial 11 (Express, pg,
    node-redis) set `[redact] fields = ["$.name", ...]`. The app read a
    product row from Postgres, and the rule masked its `name`. Then the app
    cached the row with `SET product:1 '{"id":1,"name":"Mug",...}'`, and the
    capture kept `"name":"Mug"` in clear. The scrub replaces a known secret
    in other text only when the secret has 4 or more characters
    (`MIN_SCRUB_CHARS`), because a short value such as `1` matches unrelated
    text. In replay the app got the masked row and wrote the mask, so the
    cache write did not match. `check` gave `FAIL incomplete (seeded)` with
    "the capture already holds this call, and the app made it once more".
    This named a later call, not the cause. Each change below has a
    regression test:
    - **Field rules inside JSON text.** Redaction reads each string that
      starts with `{` or `[` as JSON text: cache arguments and results,
      database parameters and row values, text bodies, and strings in JSON
      bodies and job messages. Each field rule applies there by its last
      name at any depth, as in a dependency result. Each secret name masks
      the strings under it. Only the bytes of a hidden value change, to the
      mask as a JSON string. The key order, the spacing, and the other
      escapes stay, because the app gets the recorded bytes back (decision
      153). A mask holds only ASCII characters that neither
      `JSON.stringify` nor `serde_json` escapes. So the replayed app writes
      the same text when it serializes the masked row. A number under a
      field rule becomes a string mask, as in a row.
    - **Limits.** Redaction reads JSON text of at most 256 KiB
      (`JSON_TEXT_BYTES`) and 64 levels (`JSON_TEXT_DEPTH`). Text that
      starts as JSON but is larger, deeper, or not valid is masked whole
      when it holds the quoted key of a field rule (fail closed). Other
      text of this kind does not change.
    - **Journal.** The journal finds the key of a field rule inside JSON
      text in a string (`\"name\"`) and parses that record. So a crash
      capture is masked the same way.
    - **Matching.** In replay, a recorded mask inside JSON text in a cache
      argument or a database parameter matches any live JSON value at its
      place. A cache argument that is a mask matches any live string, as
      decision 165 says for database parameters. The app can write a hidden
      value that did not come from a masked input, for example a constant.
    - **First divergence.** Seeded replay runs database and cache calls
      live, so a stop at a later call can come from an earlier changed
      call. When a seeded run ends `incomplete` or `diverged`, the CLI finds
      the first live database or cache call of a driven operation that the
      recording does not hold. An answered read does not count. The CLI
      adds `replay first left the recording at <operation>: <call>` to the
      detail. When the run stopped at a call that the capture holds, or at
      no call, that first call becomes the stop, so `check`, `keep`, and
      `port` name it.

    Tests: six in `crates/engine/src/redact/json_text.rs`, two in
    `matcher.rs`, `an_unproven_run_names_the_first_call_that_left_the_recording`
    in `crates/cli/src/seeded.rs`, and the sdk-ts test "a field rule masks a
    value inside cached JSON text, and replay stays exact". The sdk-ts test
    caches a pg row with a three-letter name as JSON text in Redis. Then a
    later request in the same process reads the row back and fails. It gives
    `still_fails` in strict and seeded replay, `fixed` in both after the
    fix, and no name in clear in the capture.
    `crates/engine/src/redact.rs` is 1,368 lines, over the limit of 1,000
    for a file. Decisions 179 and 180 added only calls there, and the new
    logic is in `json_text.rs`. Step 14 splits `redact.rs`.
181. **A p99 gate run counts only on a quiet machine.** After decision 178
    the Axum p99 gate gave +5.9% (fail) right after the example scripts,
    and +2.7% (pass) on a rerun. Both runs ended at a load average of about
    9.4 on the 20-CPU Mac, and that load includes the bench itself. So the
    log does not show which run was quiet, and neither result can settle
    the gate. The owner set the rule: only a run on a quiet machine counts.
    `examples/bench.sh` now checks this:
    - Before the first round, the 1-minute load average must fall to
      `QUIET_LOAD` (default: one fifth of the CPUs, 4 on the Mac), with no
      compiler running (`rustc`, `cc`, `clang`, `ld`, `cargo`, `tsc`,
      `esbuild`). The bench waits for this for at most `QUIET_WAIT_S`
      (default 600 s).
    - The bench runs no other check during the rounds, because its own app
      and load raise the load average. Before each run, it checks again
      that no compiler runs, because a build of another task moves p99 by
      more than the target.
    - A run that is not quiet exits 3 with `NOT QUIET ...: this run does
      not count`, and gives no result. Exit 1 stays a gate failure.
    - The bench prints the load at the start and at the end.
    - The gate result for step 13 is the first quiet run on the final
      source. The +5.9% and +2.7% runs do not count.
182. **Trial 12: Fastify crash capture and `want`, one line for each
    crash, one outage warning, and lifecycle rules in `init --check`.**
    Trial 12 ran a Fastify service in Docker as user `node`. The npm
    launcher was PID 1, with `reproit run` under it. `restart: on-failure`
    was set, the journal was on a named volume, and captures went to a
    sealed S3 sink. The trial killed the app process with `kill -9` through
    `docker exec`, not PID 1. It got no crash capture and no line, and
    `want` failed 4 of 4 times.
    - **Fastify wrote no begin record.** The plugin journaled no `begin`
      for a sampled request. So a crash left no unfinished operation, and
      the supervisor deleted the journal with no capture. `want` found no
      request ID, because it reads only `begin` and `input` records. Express
      and Fastify now share one helper
      (`sdk-ts/src/middleware/begin.ts`). It journals the request when it
      arrives, and its body when it is read. The pid namespace, the journal
      deletion, the crash limit file, and the restart scan were checked,
      and they were correct.
    - **One line for each crash.** Each crash that a reader finds gives
      exactly one line, also when there is no capture. The supervisor
      prints `reproit run: the app ended with <kind>: <summary>`. For a
      journal of a process that had no clean exit, the next start prints
      `reproit: an earlier process ended without a clean exit: <summary>`.
      The summary gives the number of crash captures and the number that
      the crash limit held back, or says that no operation was in flight.
      When the supervisor finds no journal, it names the journal directory.
    - **One outage warning.** The supervisor retried the spool that it
      shares with the app, with its own outage state. So one outage gave
      the warning twice. The supervisor now adds failed captures to the
      spool, but it does not send the spool. The app sends it. A failed
      upload of the supervisor's own capture still gives one warning from
      the supervisor.
    - **Lifecycle rules.** `init` writes no `[sink] kind`, so it printed no
      rule. `init --check` now prints the rule of an `s3`, `gcs`, or
      `azure` sink.
    - **README.** The Docker example makes the journal directory, gives it
      to the app user, and sets `USER`.

    Tests: `the_supervisor_uploader_leaves_the_spool_to_the_app`,
    `an_idle_crash_is_counted_with_no_capture`, and
    `a_crash_loop_gives_one_capture_per_group_per_interval` (engine).
    `init_check_prints_the_lifecycle_rule_of_a_cloud_sink` (CLI). The
    sdk-ts `test/supervised.test.ts` runs Express and Fastify under
    `reproit run`. It checks that `want` finds a finished request, that a
    kill during a request gives one `crashed:SIGKILL` capture and one
    line, and that an idle kill gives the line only. `examples/crash.sh`
    step 4 kills the app process inside the container, during a request
    and while idle. The fix was also checked in Docker with the trial's
    stack: a kill under load, an idle kill, a second kill within the
    minute, and `docker kill` under load and idle each gave the expected
    capture and line, and `want` answered in 12.9 s.
183. **Trial 12: a read that does not return its key, and a failed seeded
    server.** Trial 12 (Fastify, pg) found two faults in seeded replay.
    Each is fixed with a regression test.
    - **A key from the query.** The app read `SELECT price_cents FROM
      products WHERE sku = $1`. The primary key is `sku`, and the row held
      only `price_cents`. Decision 95 skips a row that does not hold all
      its primary key columns, so the row was not seeded. Decision 96 then
      found no seeded row with the key `$1`. So every seeded check of the
      capture was `incomplete`, before and after the fix. The stop named a
      call that the capture holds, so no command was printed. Now a
      one-table `SELECT` that binds a column of a unique key with
      `column = $n` gives each returned row that column, with the value of
      the parameter. The binding must be a term that every returned row
      meets: a term of the `WHERE` that only `AND` and grouping
      parentheses join. A query with `OR`, a `NOT` other than `IS NOT
      NULL`, a join, a comma in `FROM`, a subquery, a function on the
      column, or an expression or a cast after the parameter binds
      nothing. Only unique key columns take a bound value. An equal key is
      the same value, but an equal number or `citext` value can have other
      text.
    - **A row by another unique key.** A row that a query found by another
      unique key (`WHERE email = $1`), and that does not return the
      primary key, takes the primary key of a recorded read row with the
      same unique key. A row that a replayed insert makes is left to that
      insert, by any unique key, not only by the primary key.
    - **No made-up keys.** A row with no known primary key is not seeded.
      A seed with a key that the database makes, or with a new key value,
      was rejected. Such a row can be the same production row as another
      seeded row whose unique columns no read returned. Then one row
      becomes two, and a write to one does not show in a read of the
      other. That gives a wrong verdict with no sign. A made-up key also
      shows in any later read of the key column, and a sequence or a check
      constraint can refuse it.
    - **What to change.** A live read can address no seeded row of a table
      that the capture read only in part, while the capture holds the same
      read (the same call key). That read takes no answer, because an
      answer never replaces a recorded call (decision 178). The reason now
      says what to change: select the primary key, filter with `column =
      $n` by a unique key, or read the whole table, then record the
      failure again. The stop has no call, so no `port` command is
      printed. A new read still takes rows with `port --answer`. A live
      row that does not return its key is found by the key that its query
      binds, so a column that no read returned still makes the result
      `incomplete`.
    - **A failed seeded server never gives a code verdict.** The trial ran
      the CLI in a container that used the host's Docker socket. The
      seeded containers made their sockets in a directory on the host, not
      in the CLI container. So the relay could not connect, and the app got
      `ECONNRESET`. The app answered 500, and compare gave
      `different_failure`. The relay closed the app's connection and kept
      no record. Now each relay records the first failure to reach its
      server, a read error from the server, and a connection above its
      limit of 64. After each run, before any verdict, the CLI reads the
      relay faults, asks both servers to answer (`SELECT 1`, `PING`), and
      reads the errors of the live calls (`server_failure`). These errors
      count: the Node.js socket codes `ECONNRESET`, `ECONNREFUSED`,
      `ECONNABORTED`, `EPIPE`, `ETIMEDOUT`, `EHOSTUNREACH`, and
      `ENETUNREACH`, the SQLSTATE classes 08, 53, and 58, the codes 57P01
      to 57P03, and the driver texts for a broken connection. Any of these
      makes the run an error that names the cause and tells how to give
      the CLI access to the servers. `check`, `keep`, and `port` fail. A
      statement timeout (57014) and other SQL errors stay code verdicts.
    - **`port` output.** `port` printed a seeded verdict without `seeded`.
      Its report now has `seeded`, as `check` has.

    Tests: `equal_bindings_are_terms_that_every_row_meets` in
    `redact/sql.rs`. In `seed/tests.rs`:
    `a_row_read_by_its_key_without_the_key_is_seeded_by_the_parameter`,
    `a_row_read_by_a_unique_key_takes_the_primary_key_of_a_recorded_row`,
    and `a_recorded_read_by_a_column_that_is_not_a_key_says_what_to_change`.
    In `seed/outage.rs`:
    `a_broken_connection_is_a_server_failure_and_an_sql_error_is_not`. In
    `crates/cli/src/seeded/tests.rs`:
    `a_relay_that_cannot_reach_its_server_records_a_fault`,
    `an_outage_is_an_error_and_never_a_verdict`, and
    `container_servers_seed_and_relay`, which now also stops the servers
    and expects an outage. The sdk-ts test "a read by a key that it does
    not select is seeded, and the fix is proven" gives `still_fails
    (seeded)` before the fix and `fixed (seeded, 1 answered call: GET
    tax.test/rate)` after it. With the key rule turned off, it gives
    `incomplete`.
184. **Trial 12: the record cost of a realistic Node.js service.** Trial
    12 measured 2 to 3 times the README cost on a Fastify, pg, ioredis, and
    fetch service. A copy of that service on the DGX (2 CPUs, the cgroup
    total of the container with the supervisor, 5 interleaved rounds of
    20,000 requests, load 2 to 6) and CPU profiles found these causes:
    - **Fastify begin record.** The plugin wrote no begin record for a
      sampled request, so its journal work was wasted on a crash. Decision
      182 fixes this with the shared helper. This branch had the same fix,
      and the merge kept the helper.
    - **fetch.** The fetch hook cloned each Request and read the stream of
      the clone, about 70 us of CPU per call. A string or byte body is now
      read from `init`. `Request` still normalizes the method, URL, and
      headers, so the call keys do not change. Streams, forms, and Request
      inputs keep the old path. The gain is about 44 us per call.
    - **Journal scan with a `$.name` rule.** The scan found the rule key in
      the record's own `name` and in the column metadata (`fields`,
      `origins`) of each database result, and parsed the record (about 8
      us each). Capture redaction never masks those parts, so the scan now
      ignores rule hits there (`redact/shape.rs`, a bounded byte walk).
      Known secrets there are still replaced, and a record that is not
      valid falls back to a full parse. A first version also skipped hits
      on column names outside the SQL text. A test showed that it left a
      `passwordHash` row value in clear, so that part was removed.
    - **Supervisor.** The supervisor costs less than 1 us per request.

    On Node.js 22 the added CPU per request went from 255 to 206 us at
    `sample = 1.0`, and from 92 to 86 us at `sample = 0.1`. On Node.js 24
    it went from 201 to 173 us, and from 54 to 55 us. The cost that stays
    at 0.1 is mostly the request context: with recording on, Node.js 22
    runs an async hook on each promise (+152 us for `POST /orders` at 0.1,
    against +77 us on Node.js 24). The SDK's own work for a request that
    is not sampled is about 3 us. The redaction parses of HTTP calls,
    cached personal data, and card numbers stay, because privacy needs
    them. So the cost is not reduced to the earlier README figures.
    Instead the README now gives the measured figures for this service,
    per route and for the mix, on Node.js 22 and 24, with the method. It
    tells users to measure the whole container, and recommends Node.js 24
    or later for a busy service. Decision 47 targets the reference
    scenario and does not change.
185. **Trial 13: port writes through the pipeline of keep.** Trial 13
    found that `port` wrote a live `api_secret` from `crypto.randomUUID()`
    into a kept check three times. The scan lets a random value pass under
    a secret name, because `keep` gives it fresh bytes first. `port` called
    the scan without fresh values, and it kept the recorded expected
    outcome.
    - **One pipeline.** `keep` and `port` share `keep::expect` and
      `keep::finish`. `expect` sets the verdict that the check holds. A
      `fixed` failure or a `changed` success stores the replayed outcome as
      expected, masked as record masks it (decision 179). Any other verdict
      that does not hold as it is gets a refusal that names the stop and
      the port command. So `port` now also refuses `different_failure` and
      `unsupported`. `finish` gives fresh random values (decision 167),
      shrinks for `keep` only, applies the limit of kept checks, and writes
      through the scan. `write` is private to `finish`, so no path writes a
      kept check without fresh values.
    - **Port does not shrink.** The changes of a port are pointers into the
      check as ported, and a shrink moves or removes them. A seeded check
      cannot shrink either. `reproit keep` shrinks a ported check through
      the same pipeline.
    - **The review list shows each whole value.** A cut at 60 characters
      hid a card number at the end of a free-text field. Each value is now
      shown whole and quoted, with control and direction characters
      escaped. So a newline or U+202E cannot hide text or make a false
      line. The capture is the bound: `decode_capture` refuses a request
      body above 256 KiB and a capture above 8 MiB.
    - **`want` exit codes.** `want` exits with 0 when the capture is in the
      sink, 1 when no instance uploaded the request before the wait ended,
      and 2 on an error. The code already did this at `f0a45ae`, and the
      trial's exit 0 did not occur again. The help and the README now name
      the codes.
    - **README.** `[sink] endpoint` wins over `AWS_ENDPOINT_URL_S3`. A
      laptop that reaches the sink by another address sets
      `AWS_ENDPOINT_URL_S3` in its own shell, and the toml has no endpoint.
      `[compare] ignore` is documented.
    - Tests: `a_port_gives_random_values_fresh_bytes`, the sdk-ts port step
      of "express: record, then replay each capture",
      `the_review_list_shows_each_whole_value`,
      `want_exits_1_when_no_instance_has_the_request`,
      `want_exits_0_when_an_instance_uploads_the_request`, and
      `the_want_help_names_the_exit_codes`.
    - **Every stored value goes through redaction (trial 13, section 8).**
      A name recorded before the `$.name` rule stayed in an SQL parameter
      of a ported check. `ported.changes` also stored it as the value
      before a `--set`. Now `keep::finish` masks the whole check with the
      record redaction and the `[redact]` rules of the project that
      `Project::find` read. It does this before it adds fresh values and
      runs the scan. This covers answers, `--set` and `--file` values, the
      new expected outcome, and values recorded before a rule. The key
      rules are those of a new expected outcome (decision 179). When the
      masking changes nothing, the check is unchanged and no replay is
      added. When it adds a mask, replay must still give the verdict that
      the check holds, or the check is refused. A card in an answer is now
      masked, not refused. The scan still refuses what redaction does not
      mask, such as an AWS key.
    - **The audit of a port holds no old value.** The value before a
      change is gone from the check, often on purpose, so the audit stores
      its mask. The reviewer sees where a value changed, not what it was.
      The value after a change is the value that the check stores at that
      place. A place that a shrink removed gets a mask too.
    - **The review list shows each stored value** (`commands/review.rs`):
      request headers and bodies, SQL parameters and rows, outbound
      requests and their responses, cache arguments, env values, answers,
      responses, and error messages, with every item of an array. It does
      not show call keys, times, body digests, or clock and random results.
      Each value is whole. The capture is the bound: `decode_capture`
      refuses a capture above 8 MiB.
    - A name with no rule has no shape that redaction can find. It still
      reaches the check, and only the review list shows it. Tests:
      `a_port_that_replaces_a_name_stores_it_nowhere`,
      `a_name_from_before_its_rule_is_masked_everywhere`,
      `redaction_of_a_kept_example_check_changes_nothing`,
      `the_review_list_shows_parameters_rows_answers_and_every_item`, and
      `a_port_masks_card_numbers_refuses_keys_and_lists_the_stored_fields`.
186. **Trial 13: reads that can reach no unread row, and one result for
    each check.** Trial 13 (Fastify, pg, Redis) found two faults in seeded
    replay and CI.
    - **A false `incomplete` from an unrelated prefix request.** A
      long-running process served `/users/does-not-matter` before the
      failing order. The id parsed to null, so the app read `SELECT ...
      FROM users WHERE id = $1` with null. Decision 96 found no seeded row
      with that key and gave `incomplete`, so the fix could not be proven
      from the real capture. `id = NULL` is never true, so the read matches
      no row. Now a live read on a table that the capture read only in
      part is also complete in these cases (`seed/reach.rs`):
      - It is a `SELECT` that the capture holds, in the same operation and
        at the same occurrence of its call key, and its live result equals
        the recorded result without the server fields. The app then saw
        what production showed it. A write and an answered read do not
        count.
      - A term `column = $n` that every row must meet has a null
        parameter.
      - A term has a parameter that the column type refuses before
        Postgres reads a row: text with no digit or a boolean for
        `smallint`, `integer`, or `bigint`, and text not in UUID form, a
        number, or a boolean for `uuid`. A mask stands for a value that
        the app had, and a number can compare with an integer as
        `numeric`, so neither counts.
      - It binds a full unique key that a recorded `SELECT` found no row
        for. That read must have had only the key in its `WHERE`, no
        `LIMIT 0`, `OFFSET`, `FETCH`, or `HAVING`, and no function in the
        select list. It must also have finished (`at_us`) before the first
        operation with a write started, because a delete, a cascade, or a
        trigger can otherwise have removed the row. A capture without
        times has no absent keys.
    - **A term must be a plain term.** The null rule puts more weight on
      the term reader. So `(id = $1) IS NULL`, `(id = $1) = false`,
      `BETWEEN`, and `CASE` now bind nothing. These were also wrong for the
      key rule of decision 183.
    - **The reason names the operation.** Each `incomplete` reason adds
      where the call ran, for example `in the prefix operation h3 (GET
      /users/:id), before the target`.
    - **A prefix request is not skipped.** Seeded replay cannot show that a
      prefix request shares no state with the target. A request can change
      state in process memory, such as a cache or a counter, that replay
      does not see. So only the "same result" rule tolerates a prefix
      read.
    - **Each check gets its own result.** One seeded kept check with no
      Docker stopped the whole `check` run with exit code 2, and the other
      checks got no verdict. Now a check that cannot run gets an error in
      place of a verdict (`FAIL error`, and `{id, label, route, error}` in
      JSON), and the other checks run. `check` exits with code 2 when a
      check could not run, else 1 when a verdict blocks. An unproven result
      still never passes (decision 178). The MCP `check` tool does the
      same.
    - **Seeded binaries per machine.** `REPROIT_SEEDED_POSTGRES_BIN` and
      `REPROIT_SEEDED_REDIS_SERVER` take the place of `[seeded] postgres`
      and `redis`, so CI needs no change to the committed
      `reproit.toml`. `REPROIT_SEEDED_POSTGRES` and `REPROIT_SEEDED_REDIS`
      already name the app's sockets, so other names were needed. A value
      must be the absolute path of a directory or a file, else the seeded
      check gets an error that names the variable. When either one is set,
      seeded replay uses the local binaries also where Docker runs. This
      serves a CLI in a container with the host Docker socket (decision
      183).

    Tests: in `seed/tests.rs`, `a_key_term_with_a_null_parameter_reads_no_row`,
    `a_parameter_that_the_key_type_refuses_reads_no_row`,
    `an_empty_read_by_a_key_shows_that_no_row_has_it`,
    `a_recorded_read_with_its_recorded_result_needs_no_seeded_key`, and
    `an_incomplete_read_names_its_operation`. In `redact/sql.rs`, new
    cases in `equal_bindings_are_terms_that_every_row_meets`, and
    `a_filter_names_its_table_without_the_alias`. In the CLI,
    `machine_paths_take_the_place_of_the_file_and_are_checked` and
    `a_check_that_cannot_run_does_not_stop_the_others`. The sdk-ts test "a
    prefix read by a null key does not make seeded replay incomplete" gave
    `incomplete (seeded)` before the fix. Now it gives `still_fails
    (seeded)` before the code fix and `fixed (seeded)` after it. It passes
    with either the null rule or the same-result rule turned off.
187. **Card separators (owner's decision: generalize the separator, do
    not add forms).** Trial 13 found `4111/1111/1111/1111` and
    `4111  1111  1111  1111` (two spaces) in clear. The rule of decision
    179 changes in its separators only. It supersedes the example
    `4111 1111-1111.1111` in decision 179, which is now not a card.
    - **Separators.** A card number can have one space, `-`, `.`, `/`, or
      a run of 2 or 3 spaces between its digits. A separator counts only
      between two digits. A run of 4 or more spaces ends the number.
    - **One kind.** A number uses one kind of separator throughout, or
      none. One space and a run of 2 or 3 spaces are different kinds. A
      number that mixes kinds, such as `4111 1111-1111.1111`, is not a
      card and stays in clear.
    - **Shape.** With one space or `-`, or with no separator, the groups
      are free, as before. With `.`, `/`, or 2 or 3 spaces, the groups
      must have the shape of a card: groups of 4 with a last group of 1 to
      4 digits, or 4-6-5 and 4-6-4. So the date `2024/01/15`, the version
      `1.2.3.4`, IP addresses, and decimals in text do not match.
    - **Luhn, brand, and length.** "Luhn, brand, and length rules stay" is
      read as the rules that the code had: 13 to 19 digits and a valid
      Luhn digit. Decision 179 removed the brand check, and this decision
      does not add it back. The letter and `_` boundary, the JSON number
      rule, and the skips of recorder fields do not change.
    - **Prefilter.** The journal prefilter reads `/` and runs of spaces as
      separators. A number with 2 or 3 spaces has the shape of a card, so
      each of its groups of 4 digits holds a byte that the prefilter
      reads. A writer that escapes `/` as `\/` is not covered, and
      serde_json and `JSON.stringify` do not escape it. `has_any` on a
      189-byte record went from 127.6 to 128.2 ns to 130.5 to 131.0 ns. On
      a 10 KB record it went from 8.95 to 8.99 us to 8.86 to 8.89 us (M1
      Ultra, release, best of 7, load average 3.8 to 4.5).
    - **Sub-runs (owner's decision).** The first version rejected a run
      that failed the rule as a whole. So `4111 1111 1111 1111 12/25` and
      `/cards/4111111111111111/2` stayed in clear. A card with an expiry
      date is a common real-world form (decision 188). Now a run that fails
      is not rejected whole. A sub-run is whole groups of the run, next to
      each other, with one kind of separator between them, or one group
      alone. Each sub-run is tested with the card rules: 13 to 19 digits,
      the Luhn check, the card shape after `.`, `/`, or 2 or 3 spaces, and
      no letter or `_` next to it. Each sub-run that passes is masked, and
      the other bytes of the run stay. Two passes pick the cards, each from
      left to right with no overlap, and each takes the longest card that a
      group starts. The first pass takes sub-runs with the groups of a
      card, and the second takes the others in the gaps. So
      `4111 1111 1111 1111 12/25` keeps `12/25`,
      `/cards/4111111111111111/2` keeps the path, and a date or a version
      in a long run stays in clear (`pii/card/sub_run.rs`).
    - **Bound and cost.** A run of n groups costs one read and at most 2 x
      19 x n window steps. A run with fewer than 13 digits, or with one
      group, costs nothing more. The prefilter tests every group start in
      one pass with no left boundary, so it finds a superset of what
      `find` finds. `has_any` and `find` on the 189-byte and 10 KB records
      did not change. A failing run of 13 or more digits costs about 80 ns
      in the prefilter and 130 ns in `find`.
    - **More false positives.** A long run now has many windows, and each
      passes the Luhn check 1 time in 10. In random data, a list of ten
      4-digit numbers with one space is partly masked 52% of the time, and
      three 13-digit times with one space 27% of the time. Lists with `/`
      or `.` are masked under 1% of the time, unless their groups have the
      card shape. The error is on the side of masking, so nothing leaks,
      but such lists lose detail in captures.
    Tests: `a_card_inside_a_longer_run_is_found`,
    `a_card_inside_a_longer_run_is_masked_in_the_capture`,
    `a_card_inside_a_longer_run_is_masked_in_the_journal`,
    `a_card_inside_a_longer_run_is_refused` (keep and port), the extended
    `the_prefilter_finds_each_card_at_each_offset`, and the port test
    `a_port_masks_card_numbers_refuses_keys_and_lists_the_stored_fields`.
    Tests: `trial_11_dotted_cards_and_more_brands_are_found` (the trial 13
    forms, `2024/01/15`, `1.2.3.4`, and mixed forms that stay raw),
    `the_prefilter_finds_each_card_at_each_offset`,
    `the_luhn_rule_masks_cards_in_the_capture`,
    `the_luhn_rule_masks_cards_in_the_journal`,
    `every_card_form_is_refused`, and
    `a_port_masks_card_numbers_refuses_keys_and_lists_the_stored_fields`.
188. **The blocker bar of an adoption trial (owner's decision).** Each
    trial since trial 9 found new edge forms and called them blockers. So
    the trial loop of step 13 had no clear end. The owner set the bar: a
    blocker is a common real-world form that leaks. A rare or made-up
    form goes into Known limits, not into the blockers. The prompt applies
    the same bar to a fault that stops the core workflow (capture, check,
    keep, CI): it is a blocker only in a common real-world case. The owner
    accepted this part: a fault that stops a common adoption path is a
    blocker, and a rare one goes into Known limits. The trial prompt states
    the rule, and asks why each blocker is common in real services.
    - **The stop condition of step 13 changed (owner's decision).** Step 13
      no longer ends with a trial that has no blocker. It ends when the
      quiet p99 gate passes after the record CPU fix, and the card sub-run
      fix of decision 187 has its tests. Then the gates, the example
      scripts, and install-test run once on the final source. Trial 14 ran
      before this change, and its findings are the step 14 backlog. They
      are not fixed in step 13. Step 14 is the readability pass with a
      hard line target. The next adoption trial runs after step 14, as one
      check and not a loop.
    - **Trial 14 findings, the step 14 backlog.** Trial 14 (Fastify, pg,
      ioredis, Node.js 24) ended with no blocker by this bar, and the
      verdict "adopt with conditions". It ran on packages from before the
      card sub-run fix and the record CPU fix, so it does not count for
      card masking or cost. Its findings are not fixed in step 13:
      - The `$.name` rule masks the `name` field of every Postgres error
        (`"error"`), so each database error replays as
        `different_failure` before the fix. The mask then also replaces the
        word `error` inside other text, such as the Redis `INFO` reply.
      - A new environment variable read at startup makes every kept check
        `diverged` in CI until each one is ported with the same answer.
      - Card forms in clear: `+` and `%20` between groups in a form body
        (the README says URL-encoded values are masked), a tab, and an
        encoded `=` before the number (`%3D`). `keep` accepts them.
      - The review list is 300 to 740 lines for one check. About 200 lines
        are `NODE_V8_COVERAGE` env reads, and one is a whole Redis `INFO`
        reply.
      - A field rule hides the clue in `diff` (both names show as
        redacted), and outbound hosts show as `redacted-<hash>.invalid`
        when their URL comes from the environment.
      - A message after a field rule changed the code path named an
        unrecorded clock call, not the mask that caused it.
      - Cost on Docker Desktop (2 CPUs, 16 concurrent): +540 us per request
        at `sample = 1.0` and +172 us at 0.1, about 2.5 times the README
        estimate. The README figures come from the DGX.
      - Failures of open triage groups keep personal data for up to 365
        days, not the 30 days of `retention_days`.
      - `remove --reason` on a kept check also deletes the raw capture,
        and `--help` does not say so.
      - Not reproduced: no "space returned" line after a full disk, and one
        failure 16 s after a crash restart that gave no capture.
      - The README is 1,200 lines, and the limits are spread over several
        sections. The trial report is in
        `~/code/reproit-adoption-trial/REPORT.md`.
      - Not reproduced: in the final gate run on the Mac, at a load of
        about 20, the SIGINT case of `signals_pass_through_to_the_child`
        timed out. The child shell still ran with its trap, so it did not
        get the signal, or it lost the trap. 30 runs of the test binary at
        a load of 40, 300 direct SIGINT sends to the same shell script, and
        a `sigwait` test of a signal sent before the wait all passed. The
        rerun of `cargo test` passed. On the timeout the test kills only the
        supervisor, so the child keeps the output pipe open and a caller
        that reads it waits.
189. **The record cost of a secret of digits in a request.** After
    decision 187, the quiet Axum p99 gate on the Mac failed: +8.78%, with
    record CPU 565 us per request against 505 to 507 us after decision
    178. A bisect over each merge on one host (DGX, 3 rounds each) found
    the step at the card-forms merge (537 us before, 570 us after, 580 to
    590 us at the end). The later merges (field rules in JSON text, mask
    matching, `shape.rs`, seed and keep) stayed inside the noise. A log of
    each journal record showed the cause. The app reads its port from the
    environment, so the port is a known secret, and each request has it in
    its Host header. Decision 179 parses a record that holds a secret of
    digits, because a mask in a JSON number breaks the record. The scan
    applied this rule before it checked that the record uses the secret.
    An environment value is replaced only inside an effect, so each request
    record was parsed with no change. An app that reads `PORT=8080` has the
    same cost.
    - **Fix.** The journal scan skips a known secret that the record does
      not use, before the digit rule. The meaning of each rule does not
      change. Journal redaction of the 602-byte `begin` record went from
      18.2 us to 1.7 us. Record CPU per request went from 580 us to 535 us
      (DGX, 10 rounds), the decision 178 level.
    - **Prefilter decode.** A database time ends in `+00:00`, so the
      prefilter decoded most database records as a URL, and it built
      offsets that it did not read. One decoder now serves both callers.
      `has_any` on a 2,279-byte record went from 7.0 to 7.4 us to 4.2 us
      (DGX, release, best of 7).
    - **Bench on Linux.** `ps` on Linux gives whole seconds, so
      `examples/bench.sh` reads the CPU time from `/proc` there.
    - **Gate.** On the DGX two quiet 10-round runs of the fix gave +3.23%
      and +7.95%, so the DGX cannot settle the gate. The gate result is the
      quiet Mac run on the final source. The forced parse of each crypto
      record (about 9.6 us per request) is in the step 14 backlog, because
      a change there touches a privacy rule.
    - **Mac gate on the final source.** Quiet after 110 s (load 3.75):
      p99 +3.1% (171 us, target 5%), record CPU 500 us per request against
      565 us before the fix, off 320 us. The gate passes.

    Tests: `an_environment_number_outside_an_effect_needs_no_parse`, which
    also checks that the port is still masked inside an effect, and
    `the_prefilter_decodes_as_the_scan_decodes`.
190. **Simple product and driver adapters (owner's decision).** The owner
    found the product hard to learn: about 15 commands, a wrapper in the
    deploy, two keys, and a 1,200-line README. Step 14 changes this:
    - Six commands: `init`, `bugs`, `fix`, `keep`, `check`, and `remove`
      (see "Simple product"). `want` and `prune` are removed. `list`,
      `triage`, `debug`, `diff`, `minimize`, and `port` become `bugs`,
      `fix`, or flags of them.
    - The deploy needs no wrapper. The SDK does the memory-pressure upload
      itself, and the next start uploads a crash from the journal.
      `reproit run` stays only as an option for a crash with no restart.
    - Databases and queues go through one adapter contract (see "Driver
      adapters"). The engine owns matching, redaction, and call keys for
      every system. Step 15 adds MySQL and MongoDB through it.
    - The size budget stays at 11,500 lines for record, engine, and CLI.
      Removing commands and duplicate rules pays for the adapter contract.
    - One adoption trial runs after step 14, as a check and not a loop.
191. **Step 14 item 1: six commands, and the automatic parts.** The CLI
    now has `init`, `bugs`, `fix`, `keep`, `check`, and `remove`, with
    `run` as an option and `mcp` for agents. The choices of each part:
    - **Removed commands.** `list`, `triage`, `debug`, `diff`, `port`,
      `want`, and `prune` are removed. Triage state goes with `triage`:
      priority, assignee, state, the `triage/` items, and open groups that
      hold captures. `want` goes with the engine `wanted.rs` and the
      polling of `wanted/`. The ring of finished operations stays, because
      a crash capture takes its prefix from it. Stored captures with the
      wanted flag still decode and compare by status.
    - **`bugs`.** It lists failure groups, newest first. `bugs --captures
      [--label failure|success]` gives the rows of the old `list`.
    - **`fix`.** Its flags are `--answer`, `--set
      effect.<seq>.result=<json>`, `--debugger`, `--rr`, and `--no-replay`.
      It replays and then prints the differences of the old `diff`. An
      error identity (16 hex characters) prints only the differences. It
      prints `reproit fix <id> ... --answer` when replay stops at an
      unrecorded call.
    - **`keep`.** The write flags of `port` (`--route`, `--set` with a JSON
      pointer, `--file`, and `--answer`) are now flags of `keep`, and write
      through the same path. The stop hints of `check` and `keep` name
      `reproit keep <id> --answer`.
    - **Disk retry.** The disk-full retry ran on the wanted thread. It now
      has its own thread, `watch_disk`, with `REPROIT_DISK_RETRY_MS` for
      tests.
    - **Memory pressure in the SDK.** The SDK watches the cgroup v2 memory
      itself (engine `memory::watch` through `Recorder::watch_memory`, the
      same code as `reproit run`). It does this only when
      `REPROIT_JOURNAL_KEY` is not set, so under `reproit run` only the
      supervisor reports. A pressure mark in the journal stops the next
      start from reporting the same operation again as a crash.
    - **Expired captures.** At start, the SDK deletes `dir` sink captures,
      and local `.reproit` captures, that are older than `retention_days`.
      It reads the capture time from the capture ID, because it cannot open
      a sealed capture. New limit: `EXPIRED_CAPTURES`, 10,000 deletions per
      start.
    - **`init`.** It takes `--sink <url>`, or asks for the sink on a
      terminal. It makes the seal key pair and the mask key
      (`REPROIT_REDACT_KEY`), and runs the coverage and sink check. It
      prints the private key once and ends with the one server secret,
      `REPROIT_REDACT_KEY`. It sets the lifecycle rule for `s3` (`PUT
      ?lifecycle`) and `gcs` (`PATCH` of the bucket `lifecycle`). It
      refuses to replace a bucket rule that it did not write. For `azure`
      it prints the rule and the `az` command, because a lifecycle policy
      needs Azure Resource Manager. Plain `init` exits 1 when the check
      fails.
    - **Size.** Record, engine, and the CLI went from 21,250 lines to
      21,159 lines.

    Backlog:
    - The lifecycle rule still keeps `triaged/` for 365 days, for old data
      that the removed triage wrote.
    - `sink::load` does not validate the ID before it builds the kept path.
      `keep`, `check`, and the MCP `get` tool give it an ID that is not
      validated first. `fix` and `remove` validate the ID first.
    - `keep --set` (a JSON pointer) and `fix --set` (an effect) share a
      flag name with two meanings.
    - The GCS token scope that the lifecycle `PATCH` needs is not known.
    - `init --sink` sets no S3 endpoint.
    - MinIO and LocalStack could not be tested on strix.
192. **Step 14 items 2 to 5, and the size budget.** Items 2 to 5 are
    merged. The size budget is not met.
    - **Item 2, driver adapters.** `Call::Database` has a `system` field
      (`System`: `postgres`, `mysql`, `sqlite`, `mongodb`, `redis`). A
      Postgres call is stored without the field, so its call key does not
      change, and the committed kept checks replay with the same verdicts.
      `Call::statement()` gives each database and cache call one shape, so
      matching, masking, and the size rule have one path for every system.
      `Call::runs_seeded()` is the one rule for which systems have a seed
      part (Postgres and Redis). A changed call of a system with no seed
      part gives `unsupported (seeded)`. Redis stays stored as
      `Call::Cache`: the TS tests and the kept checks assert that form, and
      a second serde form would cost more lines than it saves. The
      `sqlx` adapter changed by two lines. `pg`, `redis`, and `ioredis` did
      not change. Gap: a new seed part still needs an edit in
      `runs_seeded` and in the server table of the CLI `seeded.rs`, so the
      Done criterion "no edit outside its own file" holds for an adapter
      with no seed part only.
    - **Item 3, trial 14 leaks.** Card forms with `+`, `%20`, a tab, and an
      encoded `=` (`%3D`) are masked in the capture and the journal, and
      `keep` refuses them: `pii::find` now also reads each text
      URL-decoded. A field rule no longer applies to an effect result that
      has an `error` key, so the `name` field of a Postgres error is not
      masked, and the word `error` stays in other text. Tests:
      `a_postgres_error_with_a_name_rule_still_fails_in_replay`,
      `a_name_rule_leaves_the_word_error_in_other_text`, and new rows in the
      card form tables. Cost: `has_any` +4% to +5% on plain records, below
      1 us on a 10 KB record. The p99 gate did not run.
    - **Item 4, readability.** Seven area passes, each in its own branch.
      `seed.rs` is split into `seed/schema.rs`, `write.rs`, `incomplete.rs`,
      and `answer.rs`. `redact.rs` is split into `redact/mask.rs` and
      `scrub.rs`. The buffer tests went to `buffer/tests.rs`. No file is
      over 1,000 lines. Duplicates merged: one JSON leaf walker in
      redaction, one record-part walker for the detector and the scrub, one
      check loop for `check` and `mcp`, one rekey rule for `keep` and the
      port step, one journal redaction helper for the live and disk-full
      paths, one stop path for seeded servers, one `Divergence::at`. One
      change is close to behavior: when the journal is made again after a
      full disk, the startup clock, random, timer, and spawn effects skip
      redaction, as on the live path.
    - **The count method.** The count stopped at the first `#[cfg(test)]`
      in a file. `journal.rs` and `keep.rs` had a test-only function in the
      middle, so about 370 production lines were not counted. The count now
      stops at a `#[cfg(test)]` module only, as decision 74 says. By this
      count, step 13 ended at 21,559 lines (not 21,250), and step 14 ends at
      20,641: record 1,921, engine 11,974, CLI 6,746.
    - **The budget of 11,500 is not met (owner's decision needed).** Item 4
      removed 918 lines with no behavior change. Each area pass stopped
      when the only cuts left changed behavior. Evidence: the record crate
      without any comment is still about 1,450 lines against its share of
      1,050. The sink has no repeated code per provider. In each area about
      60% of the comments give a privacy, cost, or safety reason. The area
      passes listed cuts that change behavior. Together they are about
      3,600 lines, so even all of them leave about 17,000:
      - CLI: the Windows AppContainer sandbox (380), the `reproit run`
        supervisor (210), seeded servers in one mode only (100), the init
        prompts and the edit diff (50), `keep --file` (10), `fix --set` as
        a JSON pointer (20, also closes the flag name item of decision 191).
      - Sink: the GCS key file, the AWS web identity, ECS, IMDS, and profile
        sources, Azure managed identity (about 200).
      - Journal: sealed crash objects (360), the crash limit file (60), the
        memory watch in the app (50), the old plain journal format (20).
      - Replay: the race order correction (150), the decision 186 read
        exceptions (240), seeding by unique keys other than the primary key
        (120), the turn gate (80), `--answer` (130), `fix <identity>` (35).
      - Redaction: the journal byte substitution and `shape.rs` (250, costs a
        parse per record), the card prefilter (100), card sub-runs (190,
        brings back a leak).
      The budget of 11,500 needs the owner to remove whole features or to
      raise the budget. Step 14 does neither.
    - **Item 5.** The README is 300 lines and shows the six commands. Limits
      are in one section. `every_readme_flag_is_in_the_help` and
      `readme_table_matches_compat_json` pass.
    - **Checks on the final source.** Linux (strix): fmt, clippy with
      warnings as errors, 412 Rust tests passed and 0 failed (6 ignored),
      TS lint, typecheck, and 71 of 71 tests. Not run: `examples/seeded.sh`,
      `acceptance.sh`, and step 4 of `init-test.sh`, which need the local
      edge proxy of the Mac. The adoption trial is for the owner.
    - **Checks on the Windows VM.** The `answer` tests never ran on Windows
      before: the test config put the backslash path of the app in a TOML
      basic string, so `reproit.toml` did not parse (also at step 13). The
      test setup now quotes the path. After that, 7 of 8 `answer` tests and
      237 of 239 engine unit tests pass. The 3 failures also fail at the
      end of step 13 or come from a rule older than step 14, so they go to
      the backlog. The full workspace run on Windows with line tables: 393
      passed, 4 failed, 5 ignored. The 4th failure is
      `a_moved_line_keeps_the_function_and_the_group`: the function name is
      empty on Windows. It fails the same way at the end of step 13 with
      full debug info, and step 14 did not change `function.rs`.
    - **Backlog.**
      - `buffer::tests::the_wait_ends_at_its_limit_and_at_shutdown` failed
        once under load on the DGX (a 3 s wait), then passed 9 times.
      - Redaction replaces a rule value of 4 or more characters inside other
        text (`Will` inside `Willow`). A whole-word rule touches the journal
        byte substitution, so it is a privacy decision.
      - A card sub-run after an escaped tab in plain text is missed by
        `find`. The journal prefilter still finds it.
      - Step 15 contract points: MongoDB statements are JSON and need JSON
        redaction, and the column rules of `redact/sql.rs` do not match the
        `?` placeholders of MySQL and SQLite.
      - The UUID-from-bytes rule is in `fresh::uuid` and in the engine
        `random_forms`. `app::fill_random` and init share a `getrandom`
        call with two error texts.
      - The TS SDK has no test of its own for `redact_outcome`.
      - `crates/engine/tests/sinks.rs` still writes a `triage/` key.
      - Windows: `a_check_that_cannot_run_does_not_stop_the_others` expects
        the Docker error, but seeded replay gives `unsupported` on Windows
        (decision 97). `a_journal_on_disk_is_sealed_and_opens_only_with_its_key`
        reads the journal through a second handle, which the Windows lock
        blocks (os error 33). `tls_errors_and_sas_tokens_stay_out_of_the_text`
        gets a connection abort (os error 10053) and not a TLS error. All
        three fail the same way at the end of step 13.
      - Windows: the SDK finds no function name for a panic frame
        (`a_moved_line_keeps_the_function_and_the_group`), so Rust error
        groups on Windows have no function. Also at step 13.
193. **The size ceiling (owner's decision).** The budget of 11,500 lines is
    replaced by a hard ceiling: record, engine, and the CLI at most 21,000
    lines, by the count of decision 192. A later feature fits under the
    ceiling or removes code. Four parts of the decision 192 list are
    removed. Every other part stays.
    - **`reproit run`.** The supervisor, its command, `supervise/`,
      `commands/run.rs`, and `tests/run.rs` are removed (CLI -359, engine
      -82). A crash is uploaded at the next start from the journal, so the
      deploy needs a restart policy and a journal on a kept volume. The SDK
      memory watch now runs whenever a cgroup v2 limit exists. A crash
      found at the next start is `crashed:unknown`, because only the
      supervisor saw the exit kind. Sealed crash objects, the crash limit
      file, and `REPROIT_JOURNAL_KEY` stay, because the next start uses
      them. The npm launcher no longer starts the app when the CLI package
      is missing. `examples/crash.sh` tests the restart path, with a
      `docker kill` during a request and of an idle app.
    - **Pressure captures are durable before the mark.** Without the
      supervisor, the SDK memory watch is the only report of an
      out-of-memory kill. It wrote the pressure mark in the journal before
      the capture left memory, so a kill between the two lost the capture,
      and the mark stopped the next start from reporting it (1 of 3
      `crash-k8s.sh` runs of `todo-express`). The capture now goes to the
      spool first (a temporary file, then a rename), and the mark follows.
      A kill between the two can give the operation twice, never zero
      times. Test: `a_kill_after_the_pressure_mark_still_reports_the_operation`.
      `crash-k8s.sh` on the DGX: 6 of 6 runs gave exactly one capture.
    - **The plain journal format.** A journal with the old `RPITJNL1` magic
      is refused at the header. A live scan skips it, and a scan of ended
      processes deletes it, because its records are plain JSON and no key
      turns them into crashes.
    - **`keep --file`** is removed. `--route`, `--set`, and `--answer`
      stay.
    - **`fix --set` takes a JSON pointer**, with the parser of `keep --set`:
      `reproit fix <id> --set '/target/effects/0/result={"ok":...}'`. The
      number is the position in the `effects` array, not `seq`. `fix` edits
      the capture before replay, so the effect override path of the matcher
      is removed. This closes the flag name item of decision 191.
194. **Trust and first use (owner's decision).** Four parts, so that a team
    can judge the data risk and try the product with no cloud.
    - **`docs/security.md`** (150 lines, linked from "What leaves your
      server" in the README): what a capture holds, the data flow, custody,
      rotation, and loss of the seal key and the mask key, the least sink
      permissions, the upload failure policy with its bounds (a queue of 16
      captures or 32 MiB, 3 tries, a 3 s connect and 30 s request timeout,
      a 64 MiB spool, a 5 s drain), and deletion. A new mask key does not
      change the error groups. A kept check compares masks exactly only
      with its own mask key ID. `remove --subject` finds only data masked
      with the key it is given. A capture sealed with a lost key cannot be
      opened, so `remove` cannot delete it, and it expires with the sink
      lifecycle rule.
    - **`reproit init --rotate-key`** makes a new seal key pair, writes the
      new public key in `[sink] public_key` (one key, the newest, so the SDK
      seals only with it), and prints the new private key once. It does not
      change the mask key. `REPROIT_PRIVATE_KEY` can hold up to 16 private
      keys, separated by white space, and every reader of sealed data
      (captures, crash objects, journal record keys, `init --check`) opens
      with any of them. An invalid entry is named by its position, never by
      its value. Tests: `a_capture_opens_with_any_key_of_a_rotation` and
      `an_old_capture_opens_after_the_key_rotates`, which runs the real
      command. The TS SDK seals through the engine, so it needed no change.
      The CLI has one lint exception, `struct_excessive_bools` on
      `init::Args`, because each bool is a flag.
    - **The README quickstart** replaces "First capture".
      `examples/quickstart` is a one-route Axum app on Postgres in Docker,
      with one planted bug: the `LEGACY` coupon has a null discount, and the
      route unwraps it. The steps use a `dir` sink, then `bugs`, `fix`
      (`still_fails (recorded)`), a one-line fix, `fix` (`fixed
      (recorded)`), `keep`, and a passing `check`.
      `examples/quickstart-test.sh` takes the shell blocks between the
      `quickstart` markers of the README and runs them in one shell, with
      no copy of the commands. `todo-axum` was not used, because its kept
      checks of planted bugs still fail by design. The test found a defect:
      `init` ran clippy in a copy of the crate only, which fails for a
      member that inherits fields from its workspace. `init` now copies the
      whole workspace and runs clippy on the member
      (`a_member_span_is_read_from_the_member`).
    - **Each verdict says how it was proven:** `fixed (recorded)`, `fixed
      (seeded)`, `fixed (2 answered calls: a, b)`, and `fixed (seeded, 2
      answered calls: ...)`, in `fix`, `keep`, and `check` text. JSON and
      MCP keep the bare enum, with the `seeded` and `answered` fields
      beside it. `keep` always printed a seeded verdict as not seeded. It
      now has a `seeded` field. Test: `every_verdict_says_how_it_was_proven`.
    - **Step 14, Windows.** The 4 failures of decision 192 are fixed:
      - `a_check_that_cannot_run_does_not_stop_the_others`: the test was
        wrong for Windows, where seeded replay is `unsupported` (decision
        97). It now checks that verdict on Windows.
      - `a_journal_on_disk_is_sealed_and_opens_only_with_its_key`: the test
        read the live journal through a second handle. It now reads through
        `Journal::view`, as the product does (decision 75), and then reads
        the file by path after the journal is closed.
      - `tls_errors_and_sas_tokens_stay_out_of_the_text`: the fake server
        closed with the TLS hello unread, so Windows reset the connection.
        The server now reads before it closes. The SAS assertions now run
        on Windows too.
      - `a_moved_line_keeps_the_function_and_the_group`: a product defect.
        MSVC debug info has no column, so the location parser took the
        line as the column and found no function. The column is now
        optional, and the MSVC forms `closure$0`, `async_fn$0`, and
        generic arguments are removed, so Rust error groups on Windows
        have the function (`a_windows_trace_is_read_by_file_and_line`).
    - **Step 14 is closed.** Checks on the final source:
      - Size: record 1,921, engine 11,910, CLI 6,437, together 20,268 by
        the count of decision 192 (20,641 at decision 192). Measured per
        branch: the removals of decision 193 took off 512 lines (the
        supervisor 441), the pressure fix added 23, and decision 194 added
        about 116 (`--rotate-key` 85, the verdicts 4, the `init` workspace
        fix the rest).
      - Linux (strix): fmt, clippy with warnings as errors, 403 Rust tests
        passed and 0 failed (6 ignored), TS lint, typecheck, and 66 of 66
        tests, and `examples/quickstart-test.sh`.
      - Windows (VM, line tables): 393 passed, 0 failed, 5 ignored.
      - Mac: `examples/seeded.sh` and `acceptance.sh` for `todo-axum` and
        `todo-express`, and `init-test.sh`, all pass. These are the only
        builds of this step on the Mac, because the scripts need the Mac
        edge proxy and a Mac binary.
      - The Axum p99 gate on a quiet Mac (load 3.72 at the start, limit
        4): +4.99%, 284 us, against the target of 5%. It passes, with a
        small margin.
      - The packages are published to the local registry, and
        `examples/install-test.sh` passes on strix and the DGX (`node:22`
        and `node:22-alpine`), the Windows VM, and the Mac.
      - The adoption trial of step 14 item 6 is for the owner.
195. **Trial 15 findings (owner's decision).** Trial 15 rejected the product
    for a Node.js install that recorded nothing, a documented
    `--rotate-key` that the installed CLI refused, and a card expiry in
    clear in a kept check. Seven items fix the findings.
    - **Unique versions.** The registry was started again empty, and 0.1.0
      was published a second time with other bytes. The tester got an old
      CLI. `prebuild.sh` now chooses `0.1.0-dev.<UTC YYYYMMDDHHMMSS>` once
      per run. The clock gives a number that grows and never repeats, also
      when a registry loses its storage. Every build gets it as
      `REPROIT_VERSION`, with the commit as `REPROIT_BUILD_ID`.
      `native/VERSION` keeps it, and a stamp per platform lets
      `stage-packages.mjs` stop when `native/` mixes two builds. The
      registry keeps its storage on the host. `registry.sh publish` stops
      before any upload if one of the eight versions exists. The install
      test installs the exact version with an empty npm cache. It requires
      that `reproit --version` names that version, and that the help of
      each command lists every flag that the README names with it.
    - **One CLI.** npm is the one way to get the CLI: `npx reproit` in a
      Node.js app, and `npm install -g @reproit/sdk` for a Rust app and
      the quickstart. The README has no `cargo install` line. A Rust app
      gets the `reproit` crate from git, and `init` adds it.
      `reproit --version` and `-V` print `reproit <version> (build <id>)`.
      `crates/cli/build.rs` takes the version from `REPROIT_VERSION` or
      the package, and the id from `REPROIT_BUILD_ID` or the 12-digit
      commit, with `-dirty` for a changed tree, or `unknown` with no git.
      A bad value stops the build. Test: `tests/version.rs`.
    - **A missing platform package fails loudly.** The cause in the trial
      was not the lockfile, which held all seven platform entries. Its
      integrity came from another publish of 0.1.0 than the registry
      served. `npm ci` warned twice that the tarball "seems to be
      corrupted", skipped the optional package, and exited 0. A clean
      `node:22` container gave the same result. Unique versions remove
      the cause. The SDK has one message for a missing platform package.
      It names `@reproit/sdk-<platform>@<version>`, why npm skips it, and
      the fix: `npm install --save-optional <package>@<version>`, a commit
      of `package.json` and `package-lock.json`, and an install without
      `--omit=optional`. That was the only command that fixed the broken
      install. The SDK prints the message once, as an error, when the app
      imports `@reproit/sdk/register` or `@reproit/sdk`. The app keeps
      serving and records nothing, because the SDK never stops the app
      for a hook failure (decision 160). Replay still exits 70. The
      launcher prints the same message and exits 1, so `npx reproit init
      --check` fails. The Rust `init --check` also fails in a Node.js
      project with the SDK and no package for this machine. This replaces
      the `npm install --include=optional` advice of decision 160. Tests:
      `without the addon the app runs and prints one error`, `without the
      platform package reproit init --check fails with the message`, and
      `a_node_project_without_its_platform_package_fails_the_check`.
    - **Card expiry and CVC by default.** A name is secret when it holds
      the word `exp` or `expiry`. The word ends at a character that is not
      a letter or digit, at a URL escape, or at a change to upper case. So
      `exp`, `exp_month`, `exp_year`, `card_exp`, `cardExpiry`, and
      `card%5Bexp%5D` are secret, and `expires`, `export`, and `regexp` are
      not. `cvc`, `cvv`, and `cvv2` were secret before. The rule applies
      wherever secret names apply: capture, journal, sink, and the re-mask
      of `keep`. A string under these names is masked. A number is masked
      only under a CVC name or an expiry month or year name, in place,
      because a scrub of `12` or `2030` would also change dates and IDs. A
      number under `exp` or `expiry` alone stays: it is often the JWT
      `exp` claim (RFC 7519), and a mask would break each replayed
      `jwt_verify`. Costs: an expiry sent as one number under `exp`, such
      as `1230`, stays in clear. A string such as `cache_expiry` is
      masked. An app that reads `exp_month` as an integer gets a mask
      string in replay, as with card numbers (decision 179). Tests:
      `a_kept_check_holds_no_card_expiry_or_cvc` and the redact tests
      for every name in JSON, nested JSON, the query, and a form body.
    - **sqlx rows.** The wrapper returned its own `PgRow`, a JSON map, and
      decoded `query_as` with serde. A tuple is a serde type, so
      `query_as::<_, (i64, String)>` compiled and failed at run time.
      `init` builds the app after its edits (`rust_edits.rs`), so a
      compiler error would have stopped it. The failure came only when a
      row was decoded, and the init fixture decoded only named structs.
      Now the wrapper returns `sqlx::postgres::PgRow`, and `query_as` and
      the new `query_scalar` take `sqlx::FromRow`, so a wrong row type is
      a compiler error that `init` reports. Record mode gives the app the
      live rows, and records the name and type OID of each column as
      `fields`, in the form of the TypeScript SDK. sqlx makes a `PgRow`
      only from the wire protocol, so replay serves the recorded rows to
      one `PgConnection` from a server in the app: a Unix socket in the
      replay directory, and on Windows a loopback socket in the same
      AppContainer, which the container can reach. A capture without
      `fields`, or with two columns of one name, fails replay with the
      reason. `init` no longer bans `sqlx::postgres::PgRow` and bans
      `sqlx::query_scalar`. `todo-axum` decodes with tuples, `FromRow`,
      `query_scalar`, and `Row::get`, and its kept checks were made again
      with `fields`. Tests:
      `recorded_rows_decode_as_tuples_structs_and_by_index_and_name`,
      `every_recorded_type_decodes`,
      `rows_that_cannot_replay_fail_with_the_reason`, the `/decode` route
      of `origins_then_seeded_replay`, and `init-test.sh`, where `check`
      gives `same` for a success that decodes a tuple.
    - **Key setup that runs again.** A second `init` changes no key and no
      file, exits 0, and says that the first `init` printed the private
      key once and saved it nowhere, and that `--rotate-key` makes a new
      pair. In the trial a second quickstart run got no private key. The
      quickstart now appends the `init` output to its git-ignored
      `init.log` with `tee -a`, so a later run finds the key. `init` still
      saves no private key. The demo clone keeps the key in `init.log`.
      Tests: `a_second_init_changes_nothing_and_names_rotate_key`, and
      `quickstart-test.sh`, which runs the quickstart twice in one copy.
    - **The first quickstart request waits for the app.** `curl -sS
      --retry-connrefused` printed "connection refused" while the app
      started. curl now tries once a second for up to 30 s with no error
      for each try, and the step prints one message and fails after 30 s.
      The app opens its database and schema before it binds the port, so
      the listen socket is the ready signal. A health route was not added,
      because `reproit::Layer` would record each poll.
    - **Checks on the final source** (commit `1beb7f96c785`):
      - Size: record 1,948, engine 11,932, CLI 6,492, together 20,372 by
        the count of decision 192, under the ceiling of 21,000.
      - Linux (strix): fmt, clippy with warnings as errors, 413 Rust tests
        passed and 0 failed (6 ignored), TS lint, typecheck, and 69 of 69
        tests, and `examples/quickstart-test.sh` with two runs in one copy.
      - Windows (VM, line tables): 403 passed, 0 failed.
      - Sandboxed replay of database rows on the Windows VM: `still_fails`
        and `same`, with `"sandboxed": true`. `acceptance.sh todo-axum`
        and `init-test.sh` pass on the DGX.
      - Published `0.1.0-dev.20261204191543` to the DGX registry. A second
        publish of it stops before any upload. `examples/install-test.sh`
        passes from an empty npm cache on strix (`node:22` and
        `node:22-alpine`), the DGX (the same), the Windows VM, and the
        Mac. Each run checks the README flags and the build id
        `1beb7f96c785`. `npm install -g` in `node:22` puts the same build
        on PATH.
      - Not run: the macOS sandbox with the new row server, and the
        adoption trial, which is for the owner.
