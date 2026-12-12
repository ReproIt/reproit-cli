# Repro It design

This file states the rules that are in force. The reasons and the history
are in `decisions.md`, by number. When a rule changes, change it here and add
a decision there.

## Product

Repro It saves failures and successes to make software more robust. When a web
server has a bug in production, a developer or an agent replays the real
request on their own machine, fixes the code, and proves the fix. The proof
becomes a check that CI runs on every change.

The loop:

1. The SDK records each request with everything it got from outside the
   process. A failure is sealed and uploaded to the team's own storage.
2. `reproit bugs` lists the failures. `reproit <id>` replays one with no
   network, database, or secrets, and gives `still_fails` or `fixed`.
3. `reproit keep <id>` saves the replay as a check in git.
   `reproit check` runs every kept check in CI.

### Mission

Make every software bug reproducible, and give proof for every fix and
every reported issue (decision 361). Web servers are the first target, not
the scope. The six commands stay the same as the target grows.

### Why Repro It exists

Long outages destroy trust, and they cost the economy heavily. Repro It,
with agents, makes outages shorter and prevents them (decision 363). This
is the direction. Only the replay of a captured failure and the kept check
are built today.

1. **Prevent.** Before a deploy, replay real traffic and real inputs
   against every change. Code, config, feature flags, and content or data
   files are all changes. Example: the CrowdStrike outage of 2024 came from
   a content file that crashed its parser. A capsule of the new file would
   have shown the crash before the release.
2. **Reproduce.** During an incident, the first failing captures reproduce
   at once with `reproit <id>`.
3. **Prove.** Before the redeploy, a fix is proven against the real failing
   inputs and the real successful inputs, so the fix does not cause a
   second outage.
4. **Incident mode (Cloud).** A sudden rise in one failure group starts an
   automatic replay and an agent fix attempt. Then the on-call engineer is
   paged with the capsule, the proposed fix, and the proof (see "Cloud and
   business model").
5. **Stated limit.** Some outages come from the interaction between
   machines: DNS, network partitions, capacity, retry storms, and
   cascading failures. They need distributed capture across services.
   That is a later direction, and nothing in the product claims it now.

### General model

This is the design direction. Only the web server part is built (see
"Scope").

A capsule is code, plus the ordered stream of every input that the code
received at its boundary, plus the expected outcome.

- **Entry events.** An entry event can be of any kind: an HTTP request, a
  queue message, a scheduled tick, argv and stdin, terminal keystrokes, GUI
  and touch events (taps, clicks, keys, scrolls, resizes), and sensor
  readings. Each event has its time.
- **Outside answers.** Below the entry events, every outside answer is
  recorded and served back, as today: network, database, files, clock, and
  randomness.
- **A web request** is a stream of one entry event. Today's captures read as
  that stream, with no change to the captures (see "Record format").
- **Failure and proof.** A capsule proves a failure or a fix with crashes,
  errors, error logs, the expected value or status, and effects. For a user
  interface it also uses the UI state, as the accessibility tree or the
  view state. It never compares pixels.
- **Files.** The capsule holds the input files that the program read,
  masked. Replay puts them in a temporary folder inside the sandbox.
- **Known hard parts:**
  - A thread race gives `diverged`, as in Rust today.
  - Rendering and GPU output are compared as state, not as pixels.
  - Each platform needs its own hooks: a browser, a desktop toolkit, and
    each mobile system.

## Scope

| SDK | Servers | Hooked dependencies |
|---|---|---|
| Rust | Axum and other `tower` servers | `sqlx` Postgres, `redis`, `reqwest` |
| TypeScript (Node.js 22.18 and later) | Express 5, Fastify | `pg` (also under Prisma driver adapters, Drizzle, Knex), `redis`, `ioredis`, `undici` and `fetch`, `http`, `https` |
| Python (3.10 and later) | FastAPI, Starlette, other ASGI apps on uvicorn | none yet: drivers come in phase 2 (see "Python SDK") |

`compat.json` is the one list of supported libraries and their tested
versions. The README table is made from it.

The engine and the CLI are Rust. Replay runs on macOS, Linux, and Windows.

Not built yet (see "General model", decision 361):

- Browser frontends. Today a frontend only sends a request ID header.
- Desktop apps.
- Mobile apps.

Out of scope:

- WebSockets and server-sent events. Their captures are `unsupported`.
- Native addons and worker threads in Node.js.
- The order of calls across threads in Python (see "Python SDK").
- Thread races in Rust. A mismatch is reported as `diverged`.
- Serverless functions (AWS Lambda, Vercel functions). They freeze or stop
  the process after the response, so uploads and the journal are not
  reliable.
- A built-in fuzzer. An external fuzzer drives traffic, and the SDK captures
  the failures it causes.
- Syscall recording, process snapshots, and CPU feature matching.

## Commands

A user learns six commands. Every other action is a flag of one of them, or
happens on its own.

| Command | Job |
|---|---|
| `reproit init` | Adds the SDK to the code, writes `reproit.toml` and a GitHub Actions job that runs `reproit check` (no secret), makes the seal key, tests the sink, and runs the coverage check. Prints the secrets to set on the server. `--check` runs only the check and writes nothing. `--rotate-key` makes a new seal key. |
| `reproit bugs` | Lists failure groups, newest first, with counts and routes. `--captures` lists captures. `--label` selects failures or successes. |
| `reproit <id>` | Pulls a capture, replays it, and prints the verdict with the differences from the closest successes. Run it again after each edit. |
| `reproit keep <id>` | Replays, shrinks, masks, and scans a capture, prints the stored fields for review, and writes the check to `reproit/kept/`. |
| `reproit check` | Runs the kept checks. Used in CI. |
| `reproit remove` | Deletes a capture, a kept check (`--reason`), or every capture of one person (`--subject`). |

`reproit mcp` serves the same actions to agents (see "Agent tools").
`<id>`, `keep`, and `check` take `--no-build` and `--json`.

The replay command is the capture ID itself (decision 344). There is no
`fix` command and no alias. A capture ID is `f-` or `s-`, then the capture
time in milliseconds and more digits and hex characters. Every ID starts
with one letter, a dash, and a digit, and no command name holds a dash, so
an ID never equals a command name. A system capsule ID (`y-`, see "System
capsules") has the same form, so it needs no seventh command. A first word that is a command name
runs that command. Any other first word must be an ID, a unique ID prefix,
or an error identity, else the CLI stops with exit code 2 and lists the
commands, as for `reproit fxi`. A replay flag before a command name, as in
`reproit --no-sandbox keep <id>`, stops with exit code 2 and names the flag.
`--json` is a flag of every command.

A reader that closes stdout early, as `reproit bugs | head` does, ends
no command with an error (decision 324). The lines after that are dropped,
the command runs to its end, and it exits with its own code. Another write
error on stdout prints one line on stderr and gives exit code 2. `mcp` ends
with code 0 when the client closes stdout.

One capture or kept check that the CLI cannot read never stops a command
that reads the others (decision 302). It cannot be read when its JSON is
not valid, its format is unknown, validation refuses it, or its seal does
not open with the private key. A missing private key is a setup error, and
it stops the command. Each reader gets the object from one function, with
its reason:

- `bugs` lists the other captures. It prints one line on stderr for each
  object that cannot be read, with the reason and the exact `reproit remove
  <id>` command, and exits with code 2. The JSON on stdout keeps its shape.
- `<id>` and `keep <id>` of such an object fail with the same line.
- `check` runs the other checks. Each one that cannot be read gets its
  line and counts as a check that could not run (exit code 2).
- `remove <id>` deletes the object by its ID without reading it as a
  capture. It deletes the subject index objects that the top level of the
  opened object names. `remove --subject` deletes the same way.
- `mcp` returns the value of `--json`. Its `bugs` holds only the captures
  that can be read. Its `check` holds `id`, `reason`, and `kept` for each
  check that cannot be read.

## How a bug becomes replayable

The outcome of a request depends on three things:

1. Inputs from outside the process: the request, dependency responses, the
   clock, randomness, timers, the environment, and results of secret-based
   crypto.
2. The order in which async work completes.
3. State: external state (database, cache), and memory state from earlier
   requests.

The SDK records 1 and 2 for each operation. External state comes from the
recorded dependency responses, or from a seeded database (see "Seeded
replay"). Memory state comes from a replay of the startup and of the
operations before the target. A memory snapshot is not used, because a new
build cannot load the memory of an old build.

## Components

| Component | Crate or package | Job |
|---|---|---|
| Record | `reproit-record` | Record types, canonical encoding, validation, limits, `reproit.toml` |
| Engine | `reproit-engine` | Capture buffer, journal, redaction, sealing, sinks, matching, replay serving, timers, compare, seeding rules, minimize |
| Rust SDK | `reproit` | Hooks and the `tower` layer |
| TypeScript SDK | `@reproit/sdk` | Patches and middleware. Uses the engine through N-API |
| Python SDK | `reproit-sdk` (import `reproit`) | Hooks, ASGI middleware, and the runner. Uses the engine through PyO3 |
| CLI | `reproit-cli` (binary `reproit`) | The commands, app start, sandbox, seeded servers |

The engine is the one implementation of every rule. The SDKs only hook calls
and give them to the engine.

## Modes

| Mode | Set by | On an SDK fault |
|---|---|---|
| `record` | Production default | Fail open: the app continues, the capture is dropped and counted |
| `replay` | The CLI, for `reproit <id>`, `keep`, and `check` | Fail closed: replay stops with a clear result |
| `off` | `REPROIT_MODE=off` | The SDK does nothing |

The SDK never changes app behavior in `record` mode. This includes return
types: a wrapper returns the same types as the library it wraps.

`[capture] required = true` in `reproit.toml` asks for capture. Then a start
where `record` mode cannot run fails, so a deploy with capture off fails
like any other config error (decision 256). This is a check at start only.
After the start, a fault never stops the app.

`REPROIT_FAULT=begin|effect|end|sink` makes the engine panic at that point in
`record` mode. Tests use it to prove fail-open.

## Hooks

### Rust SDK

Rust cannot patch functions. The SDK supplies replacements, and the
`clippy.toml` that `init` writes bans the raw calls with `disallowed-methods`
and `disallowed-types`. Clippy then proves that capture is complete. `init`
writes bans only for crates in `Cargo.toml` and `std`. `reproit::serve`
takes what `axum::serve` takes, a `tokio::net::TcpListener`, and also a
`reproit::net::TcpListener` or an address (decision 230).

| Source | Banned | Replacement |
|---|---|---|
| Inbound HTTP | `axum::serve`, `tokio::net::TcpListener::bind` | `reproit::serve`, `reproit::net::TcpListener::bind`, and `reproit::Layer` |
| Outbound HTTP | `reqwest::Client::execute`, `RequestBuilder::send`, `reqwest::get`, and the `reqwest` client types | `reproit::http::Client` |
| Database | `sqlx` pool connect and query functions, `PgArguments`, the MySQL pool types, `Transaction`, `PoolConnection`, `PgConnection`, `MySqlConnection`, `Executor` | `reproit::sqlx::PgPool`, `MySqlPool`, `query`, `query_as`, `query_scalar`, their `_with` forms, `raw_sql`, `postgres::PgArguments`, `mysql::MySqlArguments`, `Transaction`, `PoolConnection`, `PgConnection`, `MySqlConnection`, `Executor` |
| Redis | `redis::Client::open`, `redis::cmd` | `reproit::redis::Client`, `reproit::redis::cmd` |
| Clock | `SystemTime::now`, `Instant::now`, `chrono::Utc::now`, `chrono::Local::now` | `reproit::time` |
| Randomness | `rand::random`, `rand::rng`, `rand::thread_rng`, `getrandom::fill`, `OsRng`, `ThreadRng`, `Uuid::new_v4` | `reproit::rand`, `reproit::uuid` |
| Timers | `tokio::time::sleep`, `interval`, `timeout`, `std::thread::sleep` | `reproit::time` |
| Tasks | `tokio::spawn` | `reproit::spawn` |
| Environment | `std::env::var`, `var_os` | `reproit::env` |
| Secret crypto | `jsonwebtoken::encode` and `decode`, `argon2` hash and verify | `reproit::crypto` |

Rows from `reproit::sqlx` are `sqlx::postgres::PgRow`, and `query_as` and
`query_scalar` take `sqlx::FromRow`, so app code that decodes with tuples,
`FromRow`, or `Row::get` compiles with no change. A wrong row type is a
compiler error, which `init` reports. A query records the name and type OID
of each column as `fields`, in the form of the TypeScript SDK. In replay,
`sqlx` gets the recorded rows from a server in the app that answers one
query over the wire protocol (`reproit_wire_postgres::server`). Its socket
is in the replay directory, and on Windows it is a loopback socket inside
the same AppContainer. A capture with
no `fields`, or with two columns of one name, fails replay with the reason.

Each value is recorded from its binary cell by one codec
(`reproit_wire_postgres::value`), and replay makes the same bytes again. Text
is a JSON string and numbers are JSON numbers, so redaction reads them.
NUMERIC is an exact decimal string. DATE, TIMESTAMP, and TIMESTAMPTZ are
ISO strings. NaN and the infinities of a float are strings. BYTEA, "CHAR",
OID, TIME, TIMETZ, INTERVAL, and the network, bit, and geometric types
hold no text, so they keep their exact bytes as `\x` hex. An anonymous
record is a JSON array of `[type OID, value]` pairs.

An array with one dimension and a lower bound of 1 is a JSON array. Any
other array, also one with more dimensions, which `sqlx` does not decode,
is an object: `items` holds the nested arrays, and `lower_bounds` holds
the lower bound of each dimension, so replay makes the same bytes and the
app gets the same result as from the live database.

A range of any subtype is an object with `lower`, `upper`, `lower_inc`,
and `upper_inc`, or `{"empty": true}`. An unbounded side is null. Each
bound is in the form of the subtype, so redaction reads a text bound.
Replay writes the flags byte and the bounds again. A multirange is a JSON
array of these objects. `sqlx` has no multirange decoder, but an app can
decode one with its own `Decode`, so the replayed bytes are exact.

`sqlx` knows each type that Postgres defines by its OID, and asks the
catalog of the database about every other type. So a result also records
`types`, next to `fields`: each type that its columns reach through
arrays, domains, composite fields, ranges, and multiranges, except the
types that the codec reads with no description. Each has the `sqlx` name,
the kind, and the enum labels, the composite fields, the domain base type,
the array element type, the range subtype, or the range type of a
multirange. `sqlx` reads a multirange as a base type, so record asks the
database for its range type. Redaction treats `types` as schema, as it
does `fields`. In replay, the server in the app answers the four catalog
queries of `sqlx` (`pg_type`, `pg_enum`, `pg_attribute`, and `pg_range`)
from `types`, so `sqlx` builds the same type information as in record
mode, and `#[derive(sqlx::Type)]` types decode the same values. One
function (`PgTypes::codec`) gives the form of each recorded type for
record and replay:

- An enum and `citext` are text.
- `ltree`, `lquery`, and `ltxtquery` are their text.
- `hstore` is a JSON object, and its values can be null.
- A composite is a JSON object with one member for each field, in the form
  of the field type.
- A domain has the form of its base type.
- Arrays, ranges, and multiranges of these types have the forms above.
- `cube` holds only numbers, so it keeps its exact bytes as `\x` hex.

`types` has no count limit: the capture size limit covers its size. Types
nest at most 32 deep. A deeper description, or a loop of types, is not
valid input: record marks the capture `incomplete`, and replay fails with
the reason. This is a guard against damaged captures, not a limit on the
types that `sqlx` decodes.

A type that `sqlx` does not decode, such as `tsvector`, is not recorded:
its text would be hidden in hex. The app still gets its live rows, the
value is null in the capture, and the capture is `incomplete` with the
column and the reason.

`reproit::sqlx` has one set of statement builders for both databases
(`hooks/sqlx.rs`). The pool runs a statement: `query_as::<_, O>` gets its
database from the pool, as in `sqlx`, so app code changes only paths.
`reproit::sqlx::MySqlPool` (`hooks/sqlx_mysql.rs`) gives rows that are
`sqlx::mysql::MySqlRow`, and `execute` gives a `MySqlQueryResult` with
`rows_affected` and `last_insert_id`. A MySQL result records `rows` as
JSON objects, so the redaction rules read each value by its column name,
`fields` in the form of `reproit_wire_mysql::Column`, `rows_affected`, and
`last_insert_id`. One codec (`reproit_wire_mysql::value`) reads each value
from its binary cell and writes it again in replay: integers and floats
are JSON numbers, DECIMAL is exact text, text, dates, and times are the
text that MySQL writes, and bytes, BIT, and geometry are `\x` hex. In
replay the row server of `reproit_wire_mysql` answers one `sqlx`
connection over a socket in the replay directory, or over loopback on
Windows. A column that `sqlx` cannot describe, a value that the codec
cannot read, or two columns of one name make the capture `incomplete`.
An error keeps its SQLSTATE (`code()`) and its MySQL error number
(`number()`), and `is_unique_violation` reads both.

`query_with`, `query_as_with`, and `query_scalar_with` take
`reproit::sqlx::postgres::PgArguments` or
`reproit::sqlx::mysql::MySqlArguments`, which are one type. The `sqlx` type is opaque binary,
so the wrapper keeps the values, which go into the call key and redaction
as parameters. It has `default()` and `add()`, so `init` changes only paths.
`add` never fails, but returns the `sqlx` `Result`. An app that maps that
error with `sqlx::Error::Encode` needs a manual edit, which the build after
`init` reports.

Transactions and pooled connections have the names and shapes of `sqlx`
0.8 (`hooks/sqlx/transaction.rs`, decision 226). `pool.begin()` gives a
`Transaction` with `commit` and `rollback`, `pool.acquire()` gives a
`PoolConnection`, and `begin()` on a connection or a transaction opens a
transaction or a savepoint. Each one derefs to a `PgConnection` or a
`MySqlConnection`, so a statement runs on `&mut *tx` and `&mut *conn`, and
app code can name `E: Executor<'e, Database = Postgres>` as in `sqlx`.

- BEGIN, COMMIT, ROLLBACK, and the savepoint statements are each one
  `Call::Database`, with the SQL that `sqlx` sends. Record, replay, and
  seeded replay treat them as other statements.
- A transaction that is dropped open rolls back, as in `sqlx`. The drop
  records a ROLLBACK call at once, and `sqlx` sends the statement at the
  next use of the connection. In replay a divergence of that call has no
  caller, and the CLI reports it.
- An acquire is driver work, as a connect is: it is not recorded.
  `pool.acquire()` and `pool.begin()` take no connection at once. The
  connection leaves the pool inside the call of the first statement or
  BEGIN. So a wait for a free connection is part of that call: a crash
  during it leaves the call pending, and an acquire error is the recorded
  error of the call (decision 240). In replay a connection has no live part.
- In a seeded replay the Postgres statements of a transaction run live on
  one connection of the seeded server. The rollback of a drop waits for its
  turn on the thread of the drop, until no other call moves for `TURN_WAIT`.
- The catalog queries of a Postgres result (`types` and `origins`) run on
  the connection of the statement, also in a transaction, as the type
  queries of `sqlx` do.

Also in the SDK:

- `reproit::init!()` embeds the revision. `init` adds it and a `build.rs`.
- `reproit::log::Layer` makes `tracing::error!` count as a failure. `init`
  adds it, and `serve` warns once when it is missing.
- `reproit::log::Mask` masks each line of the `tracing` fmt output (see
  "App logs"). `init` adds it.
- `reproit::fail(message)` is a soft assertion (see "Capture").
- `reproit::job::{register, envelope, dispatch, spawn_worker}` give queue
  jobs their own operations.

Not hooked: the AWS SDK, raw `hyper`, SeaORM, and Diesel (`compat.json`
`rust.unhooked_io`). `init --check` lists them.

Offline builds: `init` writes `SQLX_OFFLINE = "true"` to
`.cargo/config.toml` when the app uses `sqlx`. The user runs
`cargo sqlx prepare`.

### TypeScript SDK

One import, `import "@reproit/sdk/register"`, patches:

- Clock and timers: `Date`, `performance.now`, `setTimeout`, `setInterval`.
- Randomness: `Math.random`, `crypto.randomUUID`, `crypto.getRandomValues`,
  `crypto.randomBytes`.
- Outbound HTTP: `undici` (which `fetch` uses), `http`, `https`.
- Drivers: `pg`, `mysql2`, `redis`, `ioredis`, `mongodb` (6.19 and later).
- Secret crypto: `jsonwebtoken`, `bcrypt`, `argon2`.
- Environment: `process.env`.
- Logs: `console.error`, pino, and winston. An error log is a failure, and
  each line of pino, winston, and `console` is masked (see "App logs").

Middleware for Express 5 and Fastify captures inbound requests. Put it
before any body parser. In record mode the first `listen` of each HTTP server
starts a watch of every request body, so a body parser before the Express
middleware still gives the recorded body (decision 264). A server that
`listen` does not start, such as `https`, has no watch. When a body parser
read the body before the middleware there, the SDK warns once with the fix
and the capture is `incomplete`.

Replay mode runs each HTTP operation on the server of the middleware: the
Fastify plugin marks its instance server, and `listen` marks a server whose
Express app holds `express()`. A helper server in the same process that
listens first does not get the operations (decision 331). Without the
middleware, the first server that listens serves.

When a library changes so that a patch cannot attach, the SDK does not patch
it, logs one warning, and marks every capture of the process `incomplete`. It
never changes app behavior.

Journal records (decision 232):

- The addon owns a 4 MiB staging buffer in native memory and gives it to
  JavaScript once, as an external `ArrayBuffer`. The SDK writes each record
  into it as a frame (the redaction kind, the length, the UTF-8 JSON) and
  publishes it with `Atomics.store` of the end offset. A record costs no
  addon call, and no record waits in JavaScript memory.
- The engine drains the published frames, redacts and seals each record,
  and writes it to the journal. Plain JSON stays in the anonymous buffer and
  never reaches a file. The SDK drains with one addon call per event loop
  turn. A record that does not fit in an empty buffer goes in its own call.
- The drain of a turn only copies the frames to a queue of at most 8 MiB.
  The journal thread redacts, seals, and writes them, on the fastest cores
  of the machine (decision 258). A full queue is written on the event loop.
  A fatal record, the exit, the end of startup, a fatal signal, a memory
  pressure report, and the `SIGTERM` drain write the queue at once, in order.
- On Unix, the addon handles `SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE`, and
  `SIGABRT`. The handler wakes a drain thread made at start, waits for the
  drain at most 1 s, then calls the handler that was there before (Node.js
  has one for WebAssembly traps), or restores the previous action and
  raises the signal again. The process ends with the same signal. Windows
  has no signal path and drains once per turn.
- When the runtime does not allow external memory, the SDK sends each
  record in its own addon call.

### Python SDK

The Python SDK (decisions 364 to 373) is a thin layer over the engine, as
the Node.js SDK is. The engine keeps every rule: the journal, redaction,
sampling, sealing, the sink, the replay channel, and seeded replay. The
Python part has the hooks, the ASGI middleware, and the shape of each
library result in replay.

**Package.** One distribution, `reproit-sdk`, with the import name
`reproit`. `sdk-py/` holds the PyO3 crate `reproit-python` (the module
`reproit._engine`) and the Python package in `sdk-py/python/reproit/`.
maturin builds it, and uv runs every build and test. The crate uses the
stable ABI (`abi3-py310`), so one wheel for each platform serves Python 3.10
and later. The CLI comes from npm, as for a Rust app.

**Start.** `python -m reproit.serve MODULE:APP [uvicorn options]` is the
start command in production and in `[app] start`. It imports
`reproit.register` before the app, loads the app, and adds the middleware
when the app has none. In record and off mode uvicorn serves it with the
given options. In replay mode nothing listens. An app that starts its own
server imports `reproit.register` first and adds
`reproit.asgi.Middleware`. The runner does not support uvicorn workers or
reload, because each worker is its own process with its own journal.
Gunicorn waits for phase 3. `reproit init` finds the one top-level
`APP = FastAPI(...)` or `Starlette(...)` and writes the start command. The
CLI runs in the environment of the app (`uv run reproit <id>`), so the
`python` of the start command finds the SDK.

**Register.** `import reproit.register` chooses the mode, opens the startup
operation, and installs the hooks: the clock and timers, randomness, logs,
the driver adapters, and the environment, which is last because the other
hooks read it as they install. An engine that does not load gives a warning
and capture off, or exit 78 under `[capture] required` (decision 267).
Replay fails closed with exit 70. Importing `reproit` alone starts nothing.

**ASGI hook.** `reproit.asgi.Middleware` turns each HTTP request into an
`http` operation.

- The route is the template of the Starlette route that takes the request,
  found with `route.matches(scope)` before the app runs: `GET
  /todos/{todo_id}`. A request that no route takes keeps its path.
- The begin record comes before the body, so a kill while the body arrives
  still finds the request (decision 327). The body is read up to 256 KiB,
  then given to the app.
- uvicorn's own `receive` and `send` are server work, not app calls.
- The end of the lifespan startup ends the startup operation. A server that
  runs no lifespan ends it at the first request. The lifespan shutdown
  drains the uploads for at most 5 s.
- An exception from the app is the error of the operation, at the
  innermost frame of the app. A 5xx with no exception is `http_5xx`. A
  dropped request is cancelled (decision 283).
- `text/event-stream` responses and WebSockets pass through. Their captures
  are `unsupported`, as in the other SDKs.

**asyncio and completion order.** One event loop runs the app, and replay
gives each awaited call its result in the recorded order.

- Each effect has a position in its operation. In replay
  `reproit.serve` runs the loop `ReplayLoop`, a `SelectorEventLoop`. A
  replayed result waits in a heap by its position. The loop releases the
  next one only when no other callback is ready. So a `gather` of three
  timers or three queries completes in the order of the recording, also
  when replay answers all of them at once.
- The loop itself keeps the real clock: `asyncio.base_events.time` is
  bound to the real `time.monotonic`. The app's clock is the hooked one.
- **Not supported:** the order of threads. A sync handler that FastAPI runs
  in its thread pool, `asyncio.to_thread`, and `run_in_executor` keep their
  results, but replay does not order calls across threads. A mismatch is
  `diverged`. `asyncio.wait_for` and other real-time timeouts are not
  virtual. Trio and the anyio Trio backend are not supported.

**Time and randomness.**

- Clock: `time.time`, `time_ns`, `monotonic`, `monotonic_ns`,
  `perf_counter`, `perf_counter_ns`, and `datetime.now`, `utcnow`, and
  `date.today`. The types `datetime.datetime` and `datetime.date` stay the
  same. The engine gives the C method entries of `now` and `utcnow` a
  function that calls the Python hook (`sdk-py/src/clock.rs`), and
  `date.today` reads the hooked `time.time`.
- Timers: `asyncio.sleep` is a `timer` effect, released by its position in
  replay. `time.sleep` is a timer too.
- Randomness: `os.urandom`, which `uuid.uuid4` and `secrets` use, and the
  functions of `random`. The hooked `random.Random` takes its bits from the
  real generator in record mode, so `random.seed` still works. A
  `random.Random` that the app makes is not hooked (see "Known limits").

**Environment.** `os.environ` reads in an operation are `env` effects. A
read from the standard library or uvicorn is runtime work and is not
recorded.

**Driver hook point.** Each library is one module in
`sdk-py/python/reproit/drivers/`, found by its file, so a new adapter edits
no shared file. A module defines `LIBRARIES` (the import names) and
`install(module)`. The SDK runs `install` when the app first imports the
library, or at once when it is loaded, as driver work, and loads no library
that the app has not loaded (decision 357). A hook that does not install
gives one warning and marks every capture `incomplete`. The adapter wraps
each library call in `reproit.hook.effect` (async) or `effect_sync`:

```python
from reproit import hook

LIBRARIES = ("asyncpg",)

def install(asyncpg):
    real = asyncpg.Connection.fetch

    async def fetch(self, query, *args, timeout=None):
        return await hook.effect(
            lambda: {"kind": "database", "call": {"sql": query, "params": list(args)}},
            lambda: _live(real(self, query, *args, timeout=timeout)),
            _records_from,
            error_of=_error_json,
            error_from=_error_from,
        )

    asyncpg.Connection.fetch = fetch
```

`live` gives the pair (the recorded value, the value for the app).
`from_recorded` and `error_from` make the library's own result and
exception in replay. The hook does the rest: the pending ticket of a call
that waits (decision 240), quiet driver work, the replay lookup, the
completion order, `diverged`, and seeded replay through `reproit._seeded`.
`hook.driver_work()` marks a pool's own work (decision 251). Seeded replay
uses `hook.seeded_address(system)` for the bridge address.

**Outbound HTTP (httpx).** `drivers/httpx.py` (decision 409) hooks
`Client` and `AsyncClient`, and so the top-level functions too. It wraps
the transport that the client picks for each request, so the client's own
work (auth, redirects, cookies, event hooks) runs in both modes.

- Each request that goes to the network is one `http` call: the method,
  the URL, the headers, and the body, as the Node.js fetch hook records
  it. A redirect is one call for each step.
- The response is read in full when it arrives. The capture stores the
  status, the headers, and the decoded body. The app gets a response that
  holds the same bytes, also from `client.stream`. A body above its limit
  marks the capture `incomplete`.
- Replay sends nothing. The transport gives the recorded response, an
  `httpx.Response` with the recorded headers (`content-encoding` too) and
  the decoded body, which the client does not decode again. A recorded
  error is the httpx exception of the same name (`ConnectError`,
  `ReadTimeout`), and the client adds the request to it.
- A request that was pending at the crash never answers. Its read timeout
  ends it with `ReadTimeout`, on the real clock of the event loop, so a
  fix that sets a timeout gives `fixed`.
- The library's own work is driver work (decision 251): making a client
  (the proxy and certificate settings), the cookie jar, and the timer of
  `Response.elapsed`. So a fix that adds a request stops at that request,
  and `keep --answer` can answer it.
- In seeded replay an outbound call still comes from the recording.

**PyMongo** (decisions 412 and 413, `drivers/pymongo.py`) supports
PyMongo 4.18 and later, the sync and the async client. From 4.18 every
command goes through `send_message` and `receive_message` of the
connection classes, so the adapter hooks the wire.

- One call is one OP_MSG request and its reply. The statement and the
  value form are those of the Node.js `mongodb` adapter: `{"collection",
  "db", "op"}`, the command document as the one parameter, and the reply as
  `{"reply": ...}` without `$clusterTime` and `operationTime`. The command
  leaves out the fields that the session, the topology, and the clock add
  at the send (`lsid`, `txnNumber`, `$clusterTime`, `autocommit`,
  `startTransaction`, `$readPreference`, the server API fields,
  `readConcern.afterClusterTime`, and `maxTimeMS` under a client timeout).
- The send waits for the reply, so a call is one effect with its result. A
  write with no acknowledgement is one effect with no result.
- Replay gives the recorded reply to the driver as its own reply message.
  The driver then makes its cursors, result types, `OperationFailure`,
  and `DuplicateKeyError`, and the session and transaction state move as
  in production. A recorded connection error comes back as the PyMongo
  error of the same class.
- `ObjectId()` is one random draw of 12 bytes.
- Driver work: the client, the topology, the pool and its connections,
  the handshake, authentication, server sessions, the monitors, SRV
  lookups, and `close`. The modules of PyMongo get the real `time`,
  `random`, and `asyncio.sleep`, so a request ID, a retry jitter, or a wait
  in server selection is not a call of the app.
- In replay each connection is one end of a local socket pair, and the
  topology is one direct server. A command of the driver's own work gets a
  stand-in reply: a writable primary of a replica set for `hello`, and
  `{"ok": 1}` for the others. An SRV name resolves to a stand-in host.
- In seeded replay the client connects to the bridge of the seeded
  MongoDB, with no TLS, no credentials, and a direct connection, whatever
  the app's URL says. The seed part is the one of the Node.js adapter
  (decision 228).

**Outbound HTTP.** httpx is the first client, in phase 2, as a driver
adapter. Until then an outbound call is not recorded, and a capture that
needs one diverges in replay.

**Masking.** The engine masks each capture with the default rules and
`[redact]`, as for every SDK. The `logging` hook masks each record before a
handler formats it: the message with its arguments, and the exception text
(decision 257). An error-level record from the app's own code in an
operation is a failure (`error_log`). `[capture] error_logs = false` turns
this off.

**Journal and crash capture.** The engine writes the journal, so a kill
(`SIGKILL`, the OOM killer) leaves every unfinished operation, and the next
start makes its crash capture. An exception that ends the process goes
through `sys.excepthook` or `threading.excepthook`, which write its error
identity as a fatal record of its operation before the exit. A thread
belongs to the operation that started it, because its hook runs outside
the context of its work. The Python SDK has no signal handler of its own,
so a fatal signal (`SIGSEGV`) is a kill for the journal. A crash in the
startup operation gives no capture, as in the other SDKs: the journal has
no finished startup to replay. A clean exit deletes a journal with nothing
unfinished.

**Fail open.** Every engine call in record mode goes through one guard: a
fault or a panic of the engine (`REPROIT_FAULT=begin`, `effect`, `end`,
`sink`) never changes a response, and the call goes on live.

**Replay channel.** The CLI starts `[app] start` with `REPROIT_MODE=replay`
and the socket of the one replay channel (decision 355). `reproit.serve`
runs the lifespan startup, connects the control channel, and runs each
operation that the CLI sends as its own task, in a copy of the startup
context. The middleware reports the outcome. A fault of the runner ends the
process with code 70.

**Seeded replay.** `reproit._seeded` reads the held and served statements
(decision 253) and runs a seeded call live, against the seeded server of
the CLI, through the same `hook.effect`. The phase 2 drivers use it.
Each wait for a seeded turn, and the wait for the next operation, runs on
its own thread, as in the Node.js SDK. The default executor of asyncio has
at most 32 threads, so more overlapping operations than that stalled.

**redis-py** (`drivers/redis.py`, decisions 406 to 408) hooks the sync and
the asyncio client of redis-py 5.0 and later. It records each reply that
the client reads, as `Call::Cache`, the same call and masks as the Node.js
adapter. In strict replay the real client runs on the recorded replies, so
the library builds its own types, its pipeline results, and its own error
classes. A `MULTI` and `EXEC` transaction records each command, as the
Node.js adapter does. A hash keeps the field order of the reply in `$keys`.
In seeded replay each pool connects to the seeded Redis through its bridge,
with database 0 and no credentials. Pub/sub, `MONITOR`, the cluster client,
Sentinel, and client-side caching are not recorded: a capture that reads
there is `incomplete`.

**asyncpg** (decisions 400 and 401, `drivers/asyncpg.py`) has the behavior
of `pg` in the Node.js SDK.

- It hooks `fetch`, `fetchrow`, `fetchval`, `fetchmany`, `execute`, and
  `executemany` of `Connection`. A pool, its connection proxy, and a
  transaction call them. Each call is `Call::Database` with the SQL and the
  parameters. `fetchval` records the row that it reads.
- A result holds the rows by column name, `fields` (the name and type OID
  of each column), `origins`, and `server_version_num`. `execute` holds its
  status string. A value that JSON has no type for is text in the form
  that Postgres reads: `Decimal`, `UUID`, a date, a time, an address, and an
  interval as its seconds. `fields` keeps the Python type of such a column,
  and bytes are `{"$bytes": base64}`. So replay gives `Record` objects with
  the same types, in the column order. A value of another type (`Point`, a
  range, a composite) marks the capture `incomplete`, and the app keeps
  its result.
- An error of the server keeps its SQLSTATE and its fields, and replay
  raises the asyncpg class of that SQLSTATE (`UniqueViolationError`).
- `prepare` gives a statement of the adapter (`drivers/asyncpg_prepared.py`,
  decision 432). Each run of it in an operation records two effects: the
  description, `DESCRIBE <sql>` with the name and type of each column and
  parameter, and the run, with its status string. In strict replay
  `prepare` replays the description of the first run, so the app reads
  the columns before the run, as SQLAlchemy does. A `prepare` that the
  server refuses records its description as the error.
- `origins` come from the generic plan of the statement, because asyncpg
  does not give the table OID of a column (decision 401).
- Driver work: connecting, the `init` of a pool's new connection, a pool's
  reset on release, and a type codec.
- In strict replay a connection has no server. The startup and the
  driver's own simple queries get an answer in the process. A type codec
  does nothing, because the recorded values are already decoded.
- In seeded replay every connection goes to the Postgres bridge of the
  channel as `reproit` with no TLS, whatever the app's URL says, and a
  masked parameter goes as its stand-in (decision 325).
- `prepare`, cursors, and the `copy_*` calls are not recorded. They mark
  the capture `incomplete`.
**psycopg and SQLAlchemy.** `drivers/psycopg.py` hooks psycopg 3, sync and
async: `execute`, `executemany` (one effect for each parameter set),
`commit`, `rollback` (recorded only in a transaction), and `connect`
(driver work). A call is the SQL in the `$1` form and the parameters as
JSON. A result has the fields of the Node.js `pg` adapter: `command`
(the tag without counts), `rowCount`, `rows` by column name, `fields` with
the type OID, `origins` from the catalog, and `server_version_num`. A cell
is the JSON that the Rust and Node.js adapters store: a boolean or number
for those types, parsed JSON, a JSON array, `$bytes` for `bytea`, and the
server's text for the others. So the masking rules see each field and
each element, and seeded replay inserts each value in its column.

- **Plain replay (decision 403).** The adapter starts a Postgres wire
  server in the app (`drivers/psycopg_wire.py`), on a Unix socket in the
  replay folder (loopback on Windows), and each connection connects to it.
  For a call, the adapter gives the connection its recorded answers and
  then runs psycopg's own call. So psycopg's loaders, row factories,
  cursors, errors, and transaction status make the app's values. A masked
  value in a typed column is sent as `text`. The server answers the
  driver's own statements: `BEGIN`, `COMMIT`, `SAVEPOINT`, `SET`, and the
  first-connect queries of SQLAlchemy.
- **Seeded replay.** A connection connects to the bridge of the seeded
  server as `reproit`. A masked parameter gets its stand-in. An answered
  read becomes a `SELECT` of the recorded rows with their types.
- **SQLAlchemy (decision 404).** `drivers/sqlalchemy.py` makes
  `Pool.connect` and statement compilation driver work, so a capture holds
  only the app's statements. SQLAlchemy over asyncpg uses the asyncpg
  adapter, which records its prepared statements (decision 432).
- **Limits.** The server reports version 17.0. `stream`, `copy`, server
  cursors, and the app's own pipelines mark a capture `incomplete`. The
  `DETAIL` of an error is not recorded, because it can hold row values.
  The key order of a `json` value is the order of the capture, not of the
  server.

**Size.** `scripts/size.mjs` counts the Python SDK as the Rust crate in
`sdk-py/src` and the Python package without `drivers/`, against the SDK
budget of 4,000 lines. Each file in `drivers/` is an adapter, with 1,000
lines.

**Flask and Django** come later. They are WSGI and run each request in a
thread. Replay cannot order calls across threads, so their captures replay
only the calls of one request in order. Overlapping requests that share
state can diverge. The design states this limit before their adapters.

**Platform wheels.** One abi3 wheel for each of Linux x86_64 and arm64
(manylinux2014), macOS arm64, and Windows x86_64.
`sdk-py/scripts/wheels.sh` builds them with maturin (decision 414). zig
links both Linux wheels against glibc 2.17 on one arm64 host. A wheel has
the build version of the npm packages and the crates in the form of
PEP 440: `0.1.0-dev.N` becomes `0.1.0.devN`. `examples/registry/pypi.sh`
runs a local registry (pypiserver), and `registry.sh publish` with a third
URL puts the wheels there in the same run as the npm packages and the
crates. An app installs the SDK with `uv pip install --index-url
URL/simple/ reproit-sdk==0.1.0.devN`.

### Driver adapters

A new database or queue is a small adapter, not a change across the engine.

- `Call::Database` has a `system` field (`postgres`, `mysql`, `sqlite`,
  `mongodb`). The statement is text for SQL systems and canonical JSON for
  document systems. `system` is left out for Postgres, so Postgres call keys
  do not change. Redis stays `Call::Cache`.
- An adapter does three things: it turns a library call into a `Call`, it
  turns the library result into a `Value`, and in replay it turns a `Value`
  back into the library's own result type. It has no matching, redaction,
  call key, journal, or upload code.
- Seeded replay is an optional second part: how to start the temporary
  server and how to write recorded rows to it. A system with no seed part
  still replays from recorded results. A capture that needs seeding then
  gives `unsupported (seeded)` with the reason, also under `check
  --seeded`.
- Each adapter has one `compat.json` entry, tested at its oldest and newest
  supported version.
- A driver's own pool is driver work: opening a connection, making a
  client, and taking a session. When it does so depends on what other
  requests did, which a replay of the prefix does not make again. So its
  clock reads and random draws are not the app's (decision 251).
- An adapter with no seed part needs no edit outside its own file, its
  `system` value, and its `compat.json` entry. A seed part also needs
  `Call::runs_seeded` and the server table in the CLI `seeded.rs`. A seed
  part in its own modules (`seed/<system>.rs` in the engine and
  `seeded/<system>.rs` in the CLI) is an adapter part for the size check
  (decision 228).
- `mysql2` (`hooks/mysql2.ts`) hooks `query` and
  `execute` of the connection class, which the callback API, pools, and
  `mysql2/promise` all call. A result stores the rows, the public fields
  of each column, and for a write the `ResultSetHeader` fields. An error
  stores `code`, `errno`, `sqlState`, `sqlMessage`, and `fatal`. Replay
  gives the library's own shapes. mysql2 connects in the connection
  constructor, so in replay each connection gets a socket that goes
  nowhere, and each protocol command (handshake, ping, reset, quit) ends at
  once. In seeded replay of MySQL every connection config goes to the
  MySQL bridge of the channel as `root` with no password and no TLS. Its seed part is
  the MySQL seed part (decision 227).
- The `sqlx` adapters run a statement on a pool or on one connection. The
  facade (`hooks/sqlx.rs`) gives each adapter a `Target`: a pool, a
  connection, or none in replay. A transaction is its statements (decision
  226), so an adapter needs no transaction code, and its seed part needs
  none either.
- `sqlx` MySQL (decision 215, `hooks/sqlx_mysql.rs` in the Rust SDK): each
  call is `Call::Database` with system `mysql` and the SQL with its `?`
  placeholders, and `CONNECT` for a pool. In seeded replay of MySQL the
  pool connects to the MySQL bridge of the channel as `root`, whatever the app's URL
  says. Its seed part is the MySQL seed part (decision 227). `init` bans the MySQL pool types when the manifest turns on
  the `mysql` feature of `sqlx`, or when the source names `MySqlPool`.
- `mongodb` (decision 214) replaces the driver's `executeOperation`, which
  runs every operation. The statement is `{"collection", "db", "op"}`, and
  the one parameter is the command document. The result is the server
  reply, and replay gives it to the operation's own `handleOk` or
  `handleError`, so the app gets the driver's cursors, result types, and
  `MongoServerError`. Values are canonical Extended JSON, except an Int32
  (a JSON integer), a double with a fraction (a JSON number), and a date
  from 1970 to 9999 (`{"$date": "<ISO>"}`). An object whose keys are not
  sorted keeps its order in `$keys`. Replay writes the same BSON bytes
  again. `ObjectId` draws its 8 random bytes as a random effect. A session
  takes a server session from the driver's pool, or makes one with a
  random ID when the pool is empty. The pool holds what earlier requests
  left, so taking one is driver work (decision 251). Its seed part
  (decision 228) is in "Seeded replay".

## Operations

An operation is one unit of work with its own capture.

| Kind | Example |
|---|---|
| `startup` | Boot: config, environment, migrations, first connections |
| `http` | One inbound request |
| `job` | One queue message, through `reproit::job::envelope` (`{job, id, parent, payload}`) |
| `task` | A spawned task that outlives its request. Stored as a child of its parent, never a capture target |
| `cron` | One scheduled run |

- A child operation stores the ID of its parent.
- After startup, a call outside any operation is not recorded. In replay
  there, the clock, randomness, and timers use the real source, and I/O
  gives `diverged`. A task spawned outside an operation has no operation.
- Driver connection work (pool connects, authentication, client IDs) runs
  live and is not recorded. A connect does nothing in replay.

## Record format

```text
Capture
  format: u32                   // capture format version, starts at 1
  id, label: Failure | Success
  revision, runtime, os, sdk_version, request_id, captured_at_ms
  startup: Operation
  prefix: [Operation]           // earlier operations in this process
  target: Operation             // the operation under test
  children: [Operation]
  expected: Outcome
  replayability                 // complete or incomplete, with the reason
  crash: Option<Crash>          // kind, memory limit, peak
  mask_key: Option<digest>      // which redaction key made the masks
  subjects: [mask]              // for remove --subject
  ported: Option<Port>          // flags of a ported check, old values masked
  proof: Option<KeptProof>      // reproduced and fixed: the systems of a kept fix

Operation
  id, kind, name, parent: Option<OperationId>, span
  input                         // request, message, or schedule
  effects: [Effect]             // in completion order
  outcome: Outcome

Effect                          // a call: its start and its end
  seq, call, call_key           // the start
  end: result { result }        // production gave the result
     | missing { waited_ms }    // the process ended, or the caller cancelled, while the call waited
     | answer { result }        // filled by --answer, not recorded
  at_us                         // completion time, for seeded order

Outcome
  status, headers, body, handled, error: Option<ErrorIdentity>
```

`format` is the capture format version. `reproit_record::FORMAT` is the
format that a build writes and reads. Format 2 stores a call as a start and
an end (decision 279). A build reads no other format. A capture of format 1
fails with an error that tells the user to capture the bug again and keep
it again. A reader reads `format` before the rest of the schema. A capture
of a newer format fails with an error that names both versions and tells
the user to upgrade the CLI, also when it has fields that the reader does
not know. A capture with no `format`, or with a value that is not a whole
number from 1 up, is invalid. A format change that old readers cannot read
gets the next number (decision 223).

The general model (see "Product") reads a capture as a stream of entry
events. Format 2 has one entry event, `target.input`, so a format 2 capture
is a stream of one event. A capture with more than one entry event needs a
new field, and that is a change that old readers cannot read, so it gets
format 3. A format 3 build must read a format 2 capture as a stream of one
event, with no step by the user. This is the one exception to "a build reads
no other format", and the change that adds format 3 also adds a test of it
(decision 361).

## Capture

- **Failure:** a response with status 5xx, a panic or unhandled rejection,
  a failed job, or a timeout. A thrown error counts only when the response is
  a 5xx.
- **Assertion:** `reproit::fail("negative balance")` in Rust or
  `reproit.fail(...)` in TypeScript marks the operation as failed. The
  response does not change. An assertion always wins over the status.
- **Error log:** the first error-level log from the app's own code inside an
  operation is a failure: `tracing::error!` through `reproit::log::Layer`,
  and `console.error`, pino, and winston. Its message is cut at 1,000
  characters. A library that logs an error it handles does not count.
  `[capture] error_logs = false` turns this off. Rust cannot patch the
  global subscriber, so `reproit init` adds the layer to the app's
  subscriber: a `registry()` chain, a `fmt()` or `fmt::Subscriber::builder()`
  chain that ends in `.init()` or `.try_init()`, `fmt::init()`, and the
  argument of `tracing::subscriber::set_global_default`. When serving starts,
  record mode looks for the layer in the current dispatcher and warns once
  if it is missing (decision 235).
- **Success:** a success is uploaded only when its path is new. The path is
  the route, the status, and the shapes of its calls: SQL without
  parameters, a URL without its query and with digit segments as `*`, a
  cache command without arguments. A budget per route and status bounds the
  uploads (see "Limits").
- **Prefix:** each process keeps a bounded ring of recent operations, and a
  capture includes it. A capture waits for open operations that overlap the
  target, up to `CAPTURE_WAIT`.
- **Sampling:** `[record] sample`, from 0.0 to 1.0, default 1.0, decides per
  request by route template whether it is recorded. A value out of range
  turns `record` mode off. Startup, jobs, and cron always record. A failure
  in a request that was not sampled gives an `incomplete` capture with no
  prefix, and boosts sampling of its route (see "Limits"). Use 0.1 for a busy
  service.
- **Error identity:** the error type, the file and function of the first
  stack frame in app code, and the route or job name. The line is shown, but
  grouping and rate limits do not use it.
- **Revision:** the git SHA of the build. Order: the value that
  `reproit::init!()` embedded, then `REPROIT_REVISION`. The TypeScript SDK
  uses `REPROIT_REVISION`, then `.reproit-revision`, then `git rev-parse`. A
  missing or invalid revision never stops the app: `record` mode prints one
  warning that names `REPROIT_REVISION` and makes no captures.
- **Bodies:** an inbound body is stored whole up to its limit, because
  replay sends it again. A larger one is stored as a digest, and the
  capture is `incomplete` with the reason `the request body of N bytes is
  over the capture limit of 262144 bytes`. The engine sets this where it
  makes every capture, also the one that the CLI makes from a sealed crash
  object, so a capture that the SDK writes always passes the validation
  of the CLI (decision 302). An
  outbound body above its limit is stored as a digest, and matching uses the
  digest.
- **Rate limits:** failures and crashes per error identity, see "Limits".
- **Streams:** replay answers a request with one response, so it cannot
  reproduce a stream. The engine marks a capture `unsupported` when its
  request has `Upgrade: websocket`, its response has status 101, or its
  response `Content-Type` is `text/event-stream` (any parameters). Header
  names and values match in any case. The Rust SDK passes an event stream
  on as it comes and stores no body for it.

## Privacy

Redaction runs in the engine before anything is written or sent: captures,
journal records, the spool, and kept checks. Both SDKs use the same engine
code.

### What is masked

- **Default masking (decision 244):** every string in a request, a
  response, an outbound HTTP call, SQL parameters and rows (Postgres and
  MySQL), MongoDB commands and results, cache values, and job messages
  gets a mask. These strings stay raw by default, because they are clearly
  not personal data: a token of at most 32 characters of `[A-Za-z0-9_.-]`
  (so no `@`), white space only, a decimal number of any length, an ISO
  date, time, or date
  and time with an optional zone (a time alone can have a sign and three
  hour digits, as a MySQL `TIME`), a UUID (`8-4-4-4-12` hex, also in braces
  or after `urn:uuid:`), and a mask. Bytes in an SQL parameter or row
  (`\x` and hex) stay too: their column type sets their form, so a mask
  would not decode in replay. Such bytes stay raw wherever they are.
  Numbers, booleans, and null stay raw. The rules below run first, so a
  value that a rule masks keeps that mask. `[redact] keep` keeps more strings
  raw (see "Keep rules").
  - JSON text in a string keeps its form, and only its string values get
    masks. Other text is masked whole. Each part of a URL path, query, and
    fragment, and of a form body, between `/`, `?`, `&`, `=`, and `#` gets
    a mask of its decoded text. A query name before `=` stays, and so do
    the scheme and the host of a URL.
  - Header values get masks, but protocol headers (`content-type`, `accept`,
    `cache-control`, `user-agent`, `access-control-*`, `sec-*`, `if-*`, and
    others in `PROTOCOL_HEADERS`) stay, because replay needs them. A
    credential header keeps its own rule. A `location` header gets the
    masks of a URL, part by part, so a client that follows a redirect in
    replay asks for the URL of the next recorded call (decision 410).
  - A cache key and a hash field stay, so seeded replay writes the keys
    that the app reads. Column metadata (`origins`, `fields`, `types`) and
    the key order of a MongoDB document (`$keys`) stay. Binary data stays,
    as a binary body does: a MongoDB `$binary` and the `$bytes` of a
    TypeScript row. In a MongoDB result, a `$regularExpression` stays,
    because the driver reads a mask in it as a string. In a MongoDB command
    it gets masks, because replay only matches it.
  - These stay as they are: SQL text (code, and seeded replay runs it), an
    environment value (its own rule), a binary body, a route template, and
    the error type, frame, and function (they group bugs). An error text
    and the error result of a call keep their words, but each value that
    default masking masked elsewhere is replaced in them.
  - An operation name is code only as a route template. A request that no
    route took (a 404, an Axum fallback, a middleware that answers before
    routing) is named by its path, and an Express or Fastify crash capture
    by its request line. Such a name, and the error route that copies it,
    get the masks of the path (decision 277). In a template, a parameter
    (`:id`, `{id}`, `*`) stays. The capture's `request_id` gets the mask
    of its `x-request-id` header.
  - The random values of the capture stay raw, as replay needs them. So
    does a key or a path that the app made from one (`todos/7/<uuid>`):
    with the random values taken out, its parts between `/` and `:` are
    plain. `keep` gives each random value a fresh one, which must replace
    it there too.
  - A checksum header of an outbound HTTP result (`x-amz-checksum-*`,
    `content-md5`, `x-goog-hash`, `x-ms-content-crc64`) whose value gets a
    mask is removed. A client checks the body against it, and no checksum
    holds for a masked body. Without the header the client checks nothing.
  - A string of a typed SQL value that is not a time or a number (a
    Postgres `point` or `cidr` in its text form) gets a mask like any text.
- **Headers:** a denylist (`authorization`, `cookie`, `set-cookie`, and
  others), plus `[redact] headers`.
- **Secret names:** a default list of names (such as `password`, `token`,
  `secret`, `session`, `sid`, `card_number`) applies to headers, query
  parameters, form bodies, and JSON keys. A secret query parameter is kept
  out of the call key.
- **Person fields:** with no rule, a name, an address, or a birth date
  under a person field name is masked as a subject (decision 221):
  `first_name`, `last_name`, `full_name`, `surname`, `<person>_name` (such
  as `customer_name` or `user_name`), a name that ends in `address` (not an
  email address) or `street`, `address_line1` to `3`, `postal_code`, `zip`,
  `postcode`, `dob`, and `birth_date`. Case and `-`, `_`, or `.` do not
  matter. They apply as secret names do: to JSON keys at any depth, form
  bodies, query parameters, SQL columns, and JSON text. `city` stays in
  clear.
- **Bare names:** a bare `name` or `display_name` (in the same forms) is a
  person field only in some places (decision 234). `username` is a person
  field everywhere (decision 221). A bare name is masked as a subject in a
  JSON object, form body, query, or SQL statement that also holds a person
  field or a key with `email` or `phone` in it, and in the parameters and
  rows of a statement on a table of people (`users`, `customers`, `people`,
  `persons`, `contacts`, `members`, `accounts`, `employees`, `patients`,
  `students`, singular or plural, in any case). A name in any other place,
  such as a product name, stays in clear.
- **Field rules:** `[redact] fields` lists JSON paths, such as `$.email`.
  `init --redact` adds rules to the defaults `$.email`, `$.password`, and
  `$.token`. A rule applies to every dependency result and to crypto claims.
  Inside JSON text (a cache value, a text body) it applies by its last name
  at any depth. It does not apply to column metadata or to an effect result
  with an `error` key.
- **SQL parameters:** a positional parameter takes its name from the
  `INSERT` column list or from `column = $n` (`column = ?` in MySQL), and
  name rules apply to it. MySQL binds an object to one `?` as `key = value`
  pairs (`SET ?`), so the keys of an object parameter get the name rules
  and the field rules.
- **MongoDB commands:** secret names and field rules apply by name at any
  depth inside the command parameter (filters, updates, documents), to each
  leaf, so an operator such as `$in` keeps its shape. Shapes and cards
  apply as in other values.
- **Environment:** an environment value is masked only when it is a
  secret: its name is a secret name or has the word `KEY`, `PASS`, `PWD`,
  `SALT`, `PEPPER`, `DSN`, or `AUTH`, or its value has a secret shape.
  A secret shape is credentials in a URL or connection string (a URL
  password, or a `key=value` part with a secret key), a private key, a
  known key or token prefix (AWS, GitHub, GitLab, Slack, Stripe, OpenAI,
  SendGrid, Google, JWT), or 20 or more token characters with at least two
  of lower case, upper case, and digits and at least 3 bits of entropy per
  character. Numbers, booleans, and other plain values stay raw, so code
  that computes with them replays the real result. A masked value is also
  masked where it appears inside a dependency call. A value under 4
  characters is masked only where it is the whole value. `[redact]
  keep_env` lists values to keep even with a secret shape.
- **Shapes:** emails, phone numbers, and US SSNs, in free text and in
  URL-decoded text. An email at a reserved test domain (`example.com`,
  `.invalid`, and others) is masked too, because test and staging systems
  give such addresses to people (decision 241). The `keep` scan still
  accepts one as test data (decision 27).
- **Cards:** a run of 13 to 19 digits that passes the Luhn check, in text, URL-decoded text, or a JSON number. Spaces,
  `-`, `.`, `/`, or runs of 2 to 3 spaces separate the groups, with one
  separator kind per number. After `.`, `/`, or a run of spaces the groups
  must have a card shape. A run that fails is searched for sub-runs that
  match. A letter or `_` next to the run blocks the match. In text, digits
  that are part of a decimal number or an exponent are no card (decisions
  219, 220). A decimal number is two groups of digits with one `.` between
  them and no other `.` next to them, so `0.24285714285714285` and
  `4111111111111111.5` stay raw, and a dotted card does not count. A `,` is
  no decimal mark, so the CSV row `4111111111111111,123` holds a card.
  An exponent is the digits after `e+` or `e-` that follow a digit
  (`1.5e-17`). A JSON number is a card only when it is a whole number.
  A typed value of a type that holds no card is no card, and the scrub
  leaves it whole (decision 249): an object with one key of `$date_ms`,
  `$date`, `$timestamp`, `$bytes`, `$binary`, `$oid`, or `$uuid`, and `\x`
  hex bytes of the Rust SDK. So a row date in milliseconds stays a date. A
  number wrapper (`$bigint`, `$numberLong`, `$numberDecimal`) can hold a
  card, so the card rule reads it. A
  `cvc`, `cvv`, or `cvv2` name is always secret. A card expiry name (the word `exp` or
  `expiry`, as in `exp_month`, `cardExpiry`, or `card[exp]`) hides its
  value only when the same JSON object also holds a card number (a value
  that the card rule matches, or a value under a card number name) or a CVC
  name. All pairs of one query or form body, and all parameters of one SQL
  statement, count as one object. There a string is masked, and a number is
  masked in place. Elsewhere the value stays, so a JWT `exp` claim and
  `cache_expiry` stay raw. `keep` uses the same rule, and its scan also
  counts a mask next to the expiry as a card.
- **Crypto:** `*_sign` output is masked. `*_hash` output gets a mask with the
  shape of a hash. JWT claims are masked after redaction.
- **Error messages:** known secrets are removed, and the home directory
  becomes `~`. In a message that the SDK cut at 1,000 characters, the start
  of a secret or of the home path at its end goes too. A whole message keeps
  its last word, also when a secret starts with it (decision 270).
- **Not masked:** clock and random results. A reserved test domain
  (`example.com` and others) is no subject, but default masking masks it.

### Keep rules

`[redact] keep` and `[redact] keep_bodies` list what default masking
leaves raw (decision 244):

```toml
[redact]
keep = ["$.title", "$.items[*].sku"]
keep_bodies = ["POST /files"]
```

- A `keep` entry is a JSON path, read as in `[redact] fields` (one matcher
  serves both). It applies from the root of a request or response body
  (inbound and outbound) and of a job message. Its last name applies at
  any depth in an SQL row, a MongoDB document, a cache value, and JSON
  text, and it keeps a positional SQL parameter whose column the SQL text
  names. So `$.title` keeps the column `title` in any table, in any case.
- A `keep_bodies` entry is a route as the capture names the operation
  (`POST /files`). It keeps the request body of that route whole, also a
  text body, which has no JSON path. Its path and headers still get masks.
- A kept value still gets the secret, field, person, shape, and card rules,
  because they run first, so `keep` never unmasks a secret, an email, a
  phone number, a card, or a person field.
- `init` writes no keep rule: only the team knows that a field holds no
  personal data.

### Masks

- A mask keeps the shape of its value (`redacted-<hex>`, an email form, a
  URL form), so the app still parses it in replay.
- A mask is HMAC-SHA256 with a key derived from `REPROIT_REDACT_KEY`, or
  from the file that `REPROIT_REDACT_KEY_FILE` names (decision 250). The
  same value gives the same mask in every process of a deployment, so
  matching and person deletion work. An email is trimmed and lowercased
  first. With no key, an empty key, or one under 32 bytes, `record` mode
  stays off: the SDK logs one error that says how to make a key, and the
  app runs as usual (decision 222). With `[capture] required`, the start
  fails instead (see "Capture required"). The capture stores which key made its
  masks (`mask_key`).
- In replay, a masked value in a call matches the recorded mask in SQL
  parameters, cache arguments, JSON bodies, header values, and text
  bodies. In SQL text, a mask matches the live text when the replay rules
  mask that text to a mask in the same place: a constant such as a seed
  email in a migration (decision 241). A raw text with no quote that
  redaction masks matches too, as a parameter does: with the key that made
  the masks it must mask to the recorded mask. Such a text is a name that
  a read of a table of people made a known value (decision 297).
- CLI output masks emails, phone numbers, SSNs, and cards in each value
  that it shows from a capture or a replay: verdict details, divergences,
  stops, answered calls, diffs, `bugs` rows, error messages, and MCP `get`.
  Numbers, and bare digits in text such as a capture ID, are not taken as
  cards, because a millisecond time can pass the card check. The `keep`
  list of stored fields shows the kept file as it is, for review
  (decision 241).
- Compare reads a recorded mask against the replayed value by one rule
  (`read_mask`), in JSON values, header values, text bodies, and JSON text
  in a string. With the key that made the mask, the replayed value must
  have the same mask. Without it (a kept check, decision 158), the same
  mask is the same, and another mask or a value that redaction leaves raw
  (a number, a boolean, null, a date or time, a UUID, a token) is a
  difference. Only other text, which the app made from masks, matches, and
  the verdict detail says `a masked value could not be compared`. A card
  number also matches (decision 179).
- A default mask is the same HMAC. The HMAC state after the key is made
  once per redactor, so a mask hashes only its value. A mask stays raw by
  default, so it is never masked again. A default mask is no subject, so
  `remove --subject` and the 4,096 limit see only the rule masks.

### App logs

The app's own log lines leave the server through the team's log shipper,
not through Repro It. The SDKs mask them too (decision 257, trial 21).

- **Where.** The log hooks mask each line before the logger writes it.
  TypeScript: pino (the JSON line of each logger and child logger), winston
  (the fields and `%s` arguments of each info object, before the formats
  make the line), and `console.log`, `info`, `warn`, `error`, and `debug`.
  Rust: `reproit::log::Mask`, a writer for the `tracing` fmt output,
  `fmt().with_writer(|| reproit::log::Mask(std::io::stdout()))`. `init`
  adds it after the first `fmt()`, `fmt::Subscriber::builder()`, or
  `fmt::layer()` with no writer of its own. An app with its own writer
  wraps it in `Mask`. Other output is not masked: `println!`, `eprintln!`,
  `process.stdout.write`, and other loggers.
- **Each copy.** npm puts a second version of a logger in the folder of the
  package that needs it, such as `node_modules/fastify/node_modules/pino`.
  `Fastify({ logger: true })` logs with that copy. So the TypeScript SDK
  hooks each copy of pino and winston that `require` or `import` resolves
  after the one import, with a `module.registerHooks` resolve hook, and the
  copy that the app's own `require` finds. The Fastify plugin also hooks the
  pino of `instance.log`, so a `loggerInstance` from a copy that no resolve
  saw is covered. All paths end in one hook of the logger prototype, which
  each child logger shares (decision 292).
- **Rules.** The rules that need no whole capture: secret names and person
  fields by key (a JSON field, or `name=value` and `name: value` in text),
  `[redact] fields`, emails, phone numbers, SSNs, cards, a word with a
  known token prefix, the token after `Bearer` or `Basic`, a URL password,
  and in record mode each secret that the journal knows from a request.
- **Fields** (decision 294). Each other string value of a structured line
  gets default masking (decision 244), as a capture value does: a pino or
  winston JSON field at any depth, and the value of each `name=value` in a
  text line, such as a `tracing` field. Only what default masking keeps
  stays raw (numbers, booleans, ISO dates and times, UUIDs, short tokens),
  and `[redact] keep` by name. One engine list names the fields that stay:
  `level`, `time`, `timestamp`, `pid`, `hostname`, `reqId`, `target`,
  `method`, `statusCode`, `responseTime`, and the message (`msg`,
  `message`, `stack`). A `url` is masked part by part, as a capture path.
  The message words stay readable, with only the rules above. A text line
  has no marked message, so a `name=value` in its words is a field too.
- **Masks.** The engine masks with the redactor of record mode, so a log
  line holds the capture mask of the same value. A support engineer finds
  the capture from the masked email in a log line. Without a valid
  `REPROIT_REDACT_KEY` there are no captures, and the masks use a key of the
  process.
- **Modes.** Masking runs in record and replay mode, and also when record
  mode is off because the redaction key is missing or not valid.
  `REPROIT_MODE=off` turns off the whole SDK, also the masking.
  `[redact] app_logs = "raw"` turns off only the masking. The default is
  `mask`.
- **Form.** A JSON line keeps its key order: only the changed string values
  are written again. A text line keeps each byte that holds no secret. A
  line with a hit loses its ANSI colors. A line is never dropped. A line
  over 1 MiB becomes a notice of its size, and so does a string over
  256 KiB. A fault in masking writes the line as it is.
- **Cost.** One scan finds no hit in most text lines, and then the line is
  not parsed. On the DGX a pino line with no hit costs 1.0 us more in
  Node.js, and a line with an email 6.0 us more (see "Overhead"). Field
  masking (decision 294) parses each JSON line: the engine alone takes
  2.4 us for a clean pino line, 1.9 us more than before.

### Sealing

- Every capture is sealed before it is written or uploaded, to
  `[sink] public_key` (age, post-quantum `age1pq1` recipients). Only the
  private key opens it. A capture holds raw random values, because replay
  needs them, so a bucket reader must not see it.
- Without `public_key`, the SDK writes and uploads nothing and logs one
  warning. An invalid key turns `record` mode off.
- Key custody (decision 236): `init` never prints a private key. It writes
  the private keys to a key file in the user config folder, `reproit/keys/`
  under `$XDG_CONFIG_HOME` or `~/.config` on Linux,
  `~/Library/Application Support` on macOS, and `%APPDATA%` on Windows. The
  file name is `<folder name>-<12 hex digits of the SHA-256 of the public
  key>.key`, so a clone or a moved project finds the file through
  `[sink] public_key`. Only the user can read the file and the folder: mode
  0600 and 0700 on Unix, a protected DACL with one entry for the user on
  Windows. `init` makes a new file only and never replaces one. `init`
  prints the path and the CI step that copies the file into the CI secret.
- The CLI reads `REPROIT_PRIVATE_KEY` first, then the key file of the
  public key. Both hold up to 16 private keys, separated by whitespace,
  newest first. A reader of sealed data tries each one. When neither has a
  key, the error names both places.
- The app never needs `REPROIT_PRIVATE_KEY`: it only seals. The key opens
  every capture, so only the people who run `reproit <id>` and CI hold it.
  When it is set and not empty in `record` mode, the engine logs one
  warning at start, in both SDKs, and the app keeps recording (decision
  231).
- `init --rotate-key` writes a new `public_key`, so new captures seal to it.
  It writes a new key file with the new key and then the old keys, before it
  changes `reproit.toml`, and then removes the old file. The old keys come
  from the old key file, or from `REPROIT_PRIVATE_KEY` for a project from
  before key files. Remove an old key when its captures expire. Rotation
  does not change the mask key. Its file moves to the name of the new key
  file.
- Mask key custody (decision 250): `init` never prints the mask key. It
  writes it beside the private key file, as `<same name>.redact-key`, with
  the same folder and file rules and no line end. `init` prints the path,
  the commands that copy the file into a secret store (`gh secret set`,
  `kubectl create secret generic --from-file`, `docker secret create`), and
  last the line `REPROIT_REDACT_KEY_FILE=<path>`, which a script can
  export. A second run finds the file through `[sink] public_key` and
  prints the line again. `--json` gives the path as `redact_key_file`.
- The engine reads `REPROIT_REDACT_KEY`, or the file that
  `REPROIT_REDACT_KEY_FILE` names, such as a mounted Docker or Kubernetes
  secret. Line ends at the end of the file are not part of the key. The file
  has the checks of the variable (32 or more bytes) and at most 4,096 bytes.
  Both variables set is an error, because two keys can differ. Each error
  is one line that names the variable or the path, never the key. The CLI
  does not look for the mask key file by itself: `remove --subject` must use
  the key that the app records with.
- Output never shows a credential that a user puts in `reproit.toml` or a
  manifest by mistake. A sink URL is shown with no user info and no query,
  and a TOML error names the line number and its bare key, never the line.
- The journal is sealed at rest with a key for each process. Each record
  keeps only its kind, its operation token, and its subject masks in clear.
  The header also holds the journal key sealed to `public_key`, so a crash
  whose process is gone still gives a sealed crash object.

### Kept checks

Kept checks are plain JSON in git. A kept check is a capture, so it has the
same `format` field and read rule (see "Record format"). `keep` protects
them:

- It replaces each random value with a fresh one and replays again. It
  stores the fresh values only when the verdict does not change. Otherwise
  it refuses and names the value that matters.
- It masks the whole check again with the current rules, including answers
  and `--set` values. A check from before decision 244 gets its default
  masks once. Its verdict stays the same, because replay matches a default
  mask, and the second pass changes nothing.
- It refuses to write unmasked emails, tokens, keys, card numbers, or values
  under secret names.
- It prints every stored field whole, escaped, for review.
- It stores the proof of a fix: the system where the failure reproduced
  and the system where the fix passed (see "Proof of a fix").

`init` writes `.github/workflows/reproit-check.yml` when the project has no
such file (decision 433). The job installs the app as its lockfile says, gets
the CLI (a Node.js app from its lockfile, a Python or Rust app from npm at
the version of the CLI that wrote the job), and runs `reproit check`. A kept
check is masked plain JSON, so the job reads no sink, no key, and no secret.
Seeded replay uses the Docker of the Ubuntu runner.

### Deletion

- Each upload indexes the masked identities it holds under `subjects/`. A
  subject is the mask of a field-rule value, a person field, an email, or a
  phone number, also one that only the shape rules find in free text. A US
  SSN or a card number that the shape rules mask is also a subject. The
  journal frame of a record keeps the same masks in clear, so a sealed
  crash is in the index. A capture holds at most 4,096 subjects. The SDK
  drops a capture with more. A journal frame keeps the first 255 subjects
  of its record.
- A capture holds the earlier operations of its process (`prefix`), so a
  person's subject is also in the index of each later capture whose prefix
  holds their request.
- `reproit remove --subject <value>` deletes every capture in the index and
  every kept check whose text holds the mask. `--dry-run` lists them. The
  value is masked as redaction masks it: an email is trimmed and lowercased,
  and a phone number gets its normal form, so any case or format the shape
  rules find gives the same mask. A field-rule or person-field value is
  masked in its subject form: trimmed, lowercase, and one space for each run
  of white space.
- A capture made with another key is not in the index.

`docs/security.md` is the version of these rules for a security team. The
README section "What leaves your server" links to it.

## Capture in any deployment

Wherever the app runs, a bug gives a capture, also a bug that kills the
process. The design needs only a process, a writable directory, and on Linux
the cgroup v2 files. It needs no cloud provider, orchestrator, or wrapper
process. It works on any VM, any container platform, and a machine under
systemd or Docker.

### Journal

- The SDK keeps in-flight operations and the ring of finished operations in a
  memory-mapped journal file. The operating system keeps the file when the
  process dies, also after `SIGKILL`, a segfault, or an out-of-memory kill.
- Each effect is written to the journal before its hook returns. A
  database, HTTP, cache, or timer call that starts goes into a registry of
  calls in flight, and leaves it when its result comes. Every 100 ms the
  disk thread writes the wall clock to the journal header, so a reader
  knows when a killed process last ran. At the same tick it writes a
  `pending` record, with the start time, for each call still in flight that
  has none yet. The effect record ends it. The Node.js SDK keeps its own
  registry and tick (decisions 240 and 246). The Node.js
  SDK writes each record into a staging buffer in native memory, and the
  engine drains the buffer into the journal: once per event loop turn, at
  once when the buffer is full, before a fatal error, at exit, before a
  memory pressure report, and on a fatal signal (decision 232, "TypeScript
  SDK"). A `SIGKILL` or an out-of-memory kill loses the records of the
  current turn and those that the journal thread has not written yet
  (decision 258).
  A finished operation is marked done. An operation with no done mark after the process
  ended is a crash.
- The engine redacts each record before it writes it. A record is scanned
  once for known secrets, their digests, rule keys, secret header names, and
  secret words, in any case, and is parsed only on a hit or with personal
  data. Personal data that is all known secrets, outside SQL text, is
  replaced in the bytes with no parse (decision 246). Only environment and
  crypto records are always parsed (decision 209). A record skips the parse
  only when the parse can mask nothing more than the known secrets. The
  parse redacts the call of a pending or settled record as an effect, so the
  substitution does too: a rule column in SQL text parses the record, and an
  environment secret is replaced (decision 347).
- An HTTP operation begins when the head of its request arrives, before the
  SDK reads the body. Each SDK journals the begin record with the headers,
  then a record with the body when it has the body. The body record has no
  headers, and the reader keeps those of the begin. So a kill while bodies
  arrive, as in an out-of-memory kill under many large requests, still
  finds each request. A request that declared a body (`content-length`
  above 0, or `transfer-encoding`) and has none in the journal ended before
  its body came. Replay in both SDKs sends its head and holds the body open,
  as production did, until the recorded crash (decision 328).
- `at_us` in both SDKs is on the engine span clock, and the journal header
  holds the wall clock of its origin. So the reader puts the last alive time
  on the span clock, and an operation in flight at a crash spans from its
  start to that time (decision 328).
- A fatal error that the process still sees (a Node.js uncaught exception, a
  Rust panic) writes its error identity to the journal before exit.
- Location: `REPROIT_JOURNAL_DIR`, default `.reproit/journal/`. Files are
  readable only by the app user (`0600`, or an owner-only ACL on Windows).
- Size: `[capture] journal_mib`, 16 MiB to 16 GiB, default 256 MiB, but at
  most an eighth of the cgroup memory limit and at least 16 MiB (decision
  231). The file is allocated at start. A 512 MiB container gets 64 MiB, or
  16 MiB with `journal_mib = 16`. At about 10 KB per operation and 100
  operations per second, 256 MiB holds about 4 minutes of history.
- When the journal overflows, every capture from it is `incomplete`.
- After a clean exit with no crash and an empty spool, the journal is
  deleted.

### Crash reports

- At start, the SDK reads the journals in its directory and uploads one
  capture for each crash group of the unfinished operations of an ended
  process. It prints one line for each crash found:
  `reproit: an earlier process ended without a clean exit: <summary>`.
- An operation keeps at most 1,024 effects. Above the limit the SDK records
  no more effects, journals an `incomplete` record with the reason `more
  than 1024 effects`, and settles the pending record of each call that it
  drops. The engine also caps each operation of a capture that it makes,
  so a journal can never give a capture that validation refuses. It keeps
  the calls with no end and the first of the others (decision 302).
- An operation that holds 1,024 effects is cut: its effects are true, and
  only what came after them is unknown. The capture is `incomplete` with
  `cut`, the list of those operations, and replay runs it (decision 306).
  Any other limit makes the whole capture `incomplete`, with no `cut`.
- A call with a pending record and no effect record becomes an effect with
  a `missing` end and `waited_ms`: the time from its start to the last
  alive time of the process. Such a capture is not `incomplete` (decision 240).
- An operation in flight at the end has the span from its start to the
  last alive time of the process. Seeded replay starts it among the other
  operations in that order, as it ran (decision 328).
- A request that its caller drops before its end (a client that
  disconnects, a timeout around the handler) ends as `cancelled` with
  status 499 (decision 303). With a call that waited then, it is a failure
  capture: the calls that the drop ended are effects with a `missing` end,
  in their places, and replay ends at them as at a crash. With none, it
  ends with no capture. A cancelled operation is never a prefix operation.
- A call that ends with no result (a cleared timer, a failed pool wait, a
  call that the app dropped) gets a `settled` record. It ends the pending
  record and adds no effect, as in a capture of the live process. An effect
  record holds `at_us`, so a crash capture has the effect times of a live
  capture (decision 283).
- An effect record after the end record of its operation stays in that
  operation, as in a capture of the live process. Fastify and pino-http log
  a line after the response, and the line reads the clock (decision 255).
- The crash limit admits one capture per crash group per minute, and holds
  back the others of the group. The admitted capture is in the spool before
  the journal is deleted, so a restart loop never leaves a group with no
  capture (decision 327).
- This needs the journal directory to survive the restart: a VM, systemd, a
  Docker restart, or a Kubernetes `emptyDir` volume. The README says so.
- The next start cannot open the old process's journal key. It uploads a
  sealed crash object that only `REPROIT_PRIVATE_KEY` opens, and the CLI
  reads it as a crash of kind `unknown`. The CLI masks it again with a
  mask key that it derives from the record key of the object. So each read
  gives the same capture, and a proof of its replay holds (decision 328).
- On Linux, the SDK polls the cgroup v2 `memory.current` and `memory.max`
  files every 50 ms on its own thread. At 90% of the limit it uploads the
  unfinished operations at once as `memory_pressure` captures, with the limit
  and the peak, once for each episode. It writes each capture to the spool
  first, then marks the operation in the journal. A kill between the two
  steps can give the operation twice, but never loses it.
- The next start counts each marked operation that was in flight at the
  end. It gives no second capture for it, and its line says
  `no new crash capture: 1 operation in flight already had a
  memory_pressure capture before the end`. The line never says that no
  operation was in flight when one was (decision 315).
- Before it reads the journal for a pressure report, the watch drains the
  Node.js staging buffer on its own thread, so the report holds the records
  of the current event loop turn, also when the JavaScript thread is busy
  (decisions 216 and 232).
  `REPROIT_MEMORY_CGROUP` names another cgroup directory to watch. It is for
  tests only. Production finds its own cgroup.

### Spool and shutdown

- Each capture goes to a bounded spool in the journal directory first,
  shared by the processes that use the directory. Then the upload queue
  sends it and deletes its spool file. So a kill after the SDK made a
  capture never loses it, also during a sink outage (decision 327). A
  capture that fails to upload after its retries stays in the spool. A
  capture that the full queue cannot take waits only in the spool. The SDK
  retries the spool at start, after each upload that works, and every 30
  seconds. When the spool is full, the oldest capture is deleted and
  counted.
- A process claims a spool file with an exclusive file lock before it sends
  it, and deletes the file before it frees the lock. A failed upload frees
  the lock, so the file waits for the next retry. The system frees the lock
  of a process that ends in any way (a normal exit, an OOM kill, `SIGKILL`),
  so the next retry of any process sends the file. A live claim is never
  sent twice (decision 334).
- The SDK logs one warning for each sink outage, one line when it sends
  spooled captures, and one warning when it deletes from a full spool.
- On `SIGTERM`, the SDK stops new uploads and drains the queue for at most 5
  seconds, then writes what is left to the spool. In Rust, `reproit::serve`
  and `serve_with_shutdown` do this. In Node.js, the SDK does it only when its
  `SIGTERM` listener is the only one. Before the drain, it ends the encoding
  of each capture that waits or is being encoded, and queues it.

### Disk full

The journal has all its blocks when it is made, so a full disk does not
stop it, and crash captures still work. Only the spool needs new space.
When it cannot take a file, the spool stops, the SDK logs one warning, and
the app continues. Captures then upload straight to the sink from memory,
and a capture whose upload fails is dropped and counted. The SDK probes the
spool every 30 seconds with a 64 KiB file, so it sees a full disk before a
failed upload needs the spool (decision 267). The spool resumes when a probe
works (decision 290). A journal that cannot be made at start stops crash
captures and the spool for that start, and the warning says so.

### Capture health

The app runs on when it cannot capture, so a health endpoint needs its own
signal (decision 242). `reproit::capturing()` and `reproit.capturing()` are
true only when a failure now is captured:

- record mode is on, so the mask key and the revision are valid,
- `[sink] public_key` is set, so a capture can be sealed,
- the journal is open, so a crash gives a capture,
- and the sink or the spool takes a failure: not both the last sink check
  or upload failed and the spool is stopped (see "Disk full").

So a sink outage alone keeps it true, because the spool keeps each capture
until the sink returns. A full disk alone keeps it true, because captures
upload (decision 290). A full spool drops the oldest capture and logs it. The
Node.js SDK also needs its own journal writer. The call reads a mutex and
two fields, and catches every panic or error. It never fails the app.

### Capture required

`capturing()` shows capture off only to a check that reads it. A deploy
must fail at once when the team asked for capture and the config turns it
off (decision 256). `[capture] required = true` in `reproit.toml` is that
request, and `init` writes it.

- At start, with the request, each reason that keeps `record` mode off
  stops the process: `REPROIT_REDACT_KEY` not set, empty, or short, no
  revision, a `reproit.toml` that is not valid, a sink URL that is not
  valid, no `[sink] public_key` or one that is not valid, and a
  `REPROIT_MODE` that is not `record`, `replay`, or `off`. The SDK prints
  one line and exits with code 78 (`EX_CONFIG`):
  `reproit: [capture] required is set, so the app does not start with
  capture off: <reason>. To run without capture, set REPROIT_MODE=off`.
  The reason is the same text as the `record mode is off` line.
- `REPROIT_MODE=off` runs the app without capture, for example in unit
  tests.
- A fault after the start never stops the app: a full disk, a sink
  outage, a journal that cannot be made, and an engine panic keep their
  fail-open rules. A journal that cannot be made at start is a disk fault,
  not a config error, so it does not stop the start either.
- Without the request, `record` mode stays off with its one line, as
  before.
- The SDK reads the request from the raw TOML of the file, so a file that
  the full parse refuses still states it. Any value but `false` asks.
- When the Node.js addon does not load (no platform package), record mode
  cannot run. The SDK reads the request from `REPROIT_CONFIG` or
  `reproit.toml` in the working directory with a line check of that rule, prints
  the required line with the load error as its reason, and exits with code
  78. `REPROIT_MODE=off` and `replay` keep their rules (decision 267).

### Sinks and credentials

The scheme of `[sink] url` selects the sink. Each one uses the standard
credentials of its platform, so a deployment needs no fixed keys where the
platform gives an identity.

| URL | Covers | Credentials, in order |
|---|---|---|
| `s3://bucket/prefix` | AWS, and S3-compatible stores (MinIO, Ceph, R2, B2, Wasabi, Spaces) | Environment variables, shared credentials file, web identity (EKS), the ECS endpoint, EC2 IMDSv2 |
| `gs://bucket/prefix` | Google Cloud Storage | `GOOGLE_APPLICATION_CREDENTIALS` key file, then the metadata server |
| `azure://account/container/prefix` | Azure Blob Storage | A SAS token or account key from the environment, then managed identity |
| `dir:///path` or a path | A local disk, NFS, or any mounted volume | File permissions |

- `cloud://` is kept for Cloud and fails with a clear error. Any other
  scheme is refused, so a typo never becomes a local directory. `[sink]` has
  no `kind` key: a config that sets one is refused with an error that says
  to delete it.
- S3 endpoint: `[sink] endpoint`, then `AWS_ENDPOINT_URL_S3`, then
  `AWS_ENDPOINT_URL`, then AWS. Region: `[sink] region`, then `AWS_REGION`,
  then `AWS_DEFAULT_REGION`, then `us-east-1`. Path-style URLs everywhere. An
  endpoint with a user, password, query, or fragment is refused.
- AWS SSO and role chaining are not supported. Credentials refresh 5
  minutes before they expire.
- Every sink error names the sink, the host, the bucket, the operation, and
  the HTTP status, with one hint for the common cause.
- The engine has the Mozilla root certificates built in and also uses the
  system store, so a slim image needs no CA package.
- At start, `record` mode tests the sink once in the background and logs one
  line. It never blocks or fails the app.
- The Node.js SDK uploads through the engine, so both SDKs use the same
  code. The CLI reads from the same sinks.
- Layout: `captures/<id>`, `subjects/<subject>/<id>`, and `check/` for the
  `init` test object.

## System capsules

This is a design (decisions 380 to 386). Only the summary ring is written,
and it is not merged (see "Summary ring"). A system capsule is the first
step toward distributed capture across services (decision 363, "Why Repro
It exists"). It does not capture DNS, network partitions, or the network
between services. It shows their effects on the services that it
captures, and nothing in the product claims more.

Heuristic, version 1: when a service makes a failure capture, the related
services also collect the past `window_s` seconds, and the CLI bundles them
into one system capsule.

### Trigger

- The failing service writes one trigger object to the team's sink after
  it queues the failure capture. The trigger holds:
  - the trace ID of the failing operation (W3C `traceparent`),
  - the failure group (the digest of the error identity key),
  - the window: its end is the end of the failing operation, its length is
    `window_s`,
  - the services in the trace that this service knows,
  - the capture ID of the failure, and the service name and revision.
- The trigger is not sealed, because each related service must read it, and
  an app has no private key. So it holds only IDs, digests, times, and
  service names. It holds no message, route, or value from a request.
- **Dedupe.** At most one system capsule per failure group per 10 minutes.
  The key is `system/triggers/<group>/<start of the 10-minute period>`. The
  service writes it only when no object has the key (S3 `If-None-Match: *`,
  GCS `ifGenerationMatch=0`, Azure `If-None-Match: *`, `create_new` for
  `dir`). The first writer wins, and the others write nothing. It also reads
  the key of the period before. When that trigger is less than 10 minutes
  old, it writes nothing. The system ID is the time of the trigger, as
  `y-<ms>-<hex>`.
- Hosted Cloud can push triggers later, in place of the poll.

### Related services

A service is named by `[system] service` in `reproit.toml`. The default is
the package name (`package.json` `name`, or the crate name).

1. **The trace tree.** Each SDK reads the W3C `traceparent` header of each
   inbound request and keeps the trace ID and the parent span ID in the
   operation. Today no SDK reads it: the Rust and Node.js SDKs read only
   `x-request-id`. Version 1 only reads the header. It never adds one to an
   outbound call, because the headers of a call are part of its recorded
   shape.
2. **The service map.** Each service learns the edges of the traces that it
   sees: the caller service from the inbound `traceparent`, and the called
   host of each outbound call that carries one. It keeps at most 256 edges,
   and writes them to `system/map/<service>` at most once an hour.
3. **The list.** `[system] services` in `reproit.toml` names more services.

The trigger names the services of 1. A service also collects when 2 or 3
links it to a service of the trigger.

### Window

- `[system] window_s`, default 120, from 10 to 900. The journal limits it:
  the operations in the window are only those that the journal still holds
  (about 4 minutes at the default size and 100 operations per second). The
  part of the window that the journal does not hold has summaries only, and
  the manifest says so.
- The summary ring (below) holds 15 minutes, so the shape of an influx
  stays when the journal rolls over.

### Summary ring

The engine keeps one summary for each second of the last 15 minutes
(decision 381). Both SDKs and the later Python SDK feed the same engine
code.

- **Each second holds:**
  - the requests and failures (a 5xx or a failure) and the largest latency
    of each route, for at most 16 routes in a second. More go to `other`.
    The ring keeps at most 1,024 route names, cut at 128 bytes. A new name
    after that goes to `other`.
  - a latency histogram of 104 buckets: exact below 4 us, then 4 buckets
    for each power of two, up to about 67 s. A percentile is the top of its
    bucket, at most 25% above the true value. Seconds merge by sum.
  - the summed latency. Over one second it is the mean number of requests
    in flight (Little's law). This is the queue depth of the service.
  - the peak pool use (in use, size, waiting), when a driver hook knows it.
  - the CPU time of the process in the second, and its resident memory.
- **Feed API** (`reproit_engine::summary::Summaries`, from
  `Recorder::summaries()`):
  - `request(route, failed, latency_us)`: each SDK calls it at the end of
    each inbound request, sampled or not. The route is the operation name.
  - `pool(Pool { in_use, max, waiting })`: a driver hook calls it when it
    sees its pool.
  - `sample()`: the disk thread calls it once a second. It reads the CPU
    time and the resident memory of the process (`getrusage` and
    `/proc/self/statm` on Linux, `proc_pidinfo` on macOS,
    `GetProcessTimes` and `GetProcessMemoryInfo` on Windows).
  - `seconds()`: the seconds of the last 15 minutes, oldest first, for the
    flush and for tests.
  - The Node.js SDK reaches `request` and `pool` through two N-API
    functions. The Python SDK reaches them through PyO3 in the same way.
- **Memory bound:** 0.85 MiB per process: 900 slots of 784 bytes with full
  route lists (705,600 bytes), and 1,024 names of 128 bytes with their table
  entries (182,272 bytes). A test fills every slot and every name and
  checks it.
- **No persistence.** The ring stays in memory, and a crash loses it
  (decision 382). The services that collect for a trigger are alive. Only
  the ring of a service that crashed is lost, and its crash capture still
  comes from the journal.
- **Overhead:** one mutex and one hash lookup in the engine per request.
  The Node.js SDK adds one N-API call per request. It must stay inside the
  Node.js CPU gate.

### Collection

- Each process polls `system/triggers/` every 10 s with one LIST call that
  starts after the last key it saw. A process reads a trigger when the
  trigger names its service, or when its map or `[system] services` links
  it to a service of the trigger.
- On a trigger, the process seals and uploads one part, in this order:
  1. every operation in the journal that holds the trace ID,
  2. a sample of the other operations in the window, evenly spread in
     time,
  3. all summaries of the ring,
  4. its service name, revision, SDK version, and the SHA-256 of its
     `reproit.toml` text (the config hash).
- **Size.** A part is at most 16 MiB. Linked operations go first. When
  they fill the part, the sample is left out and the manifest says so.
- **Never more load on a failing system.** The flush runs on its own
  thread at the lowest OS priority. It uses at most 50 ms of CPU in each
  second and uploads at most 1 MiB per second. It waits while memory
  pressure is on, while the upload queue holds failure captures, or while
  the sink fails. A part that is not done 10 minutes after its trigger is
  dropped and counted.
- The part goes to `system/<system id>/<service>/<pid>`, sealed to
  `[sink] public_key`, as every capture.

### Bundle

- `reproit <system id>` builds the manifest from the trigger and the parts.
  The manifest holds the services, their revisions and config hashes, the
  window, the trace tree, and one timeline for each process.
- **Clock skew.** Each part gives its times on its own wall clock. A trace
  edge gives a limit: a child cannot start before its parent call starts,
  and it cannot end after the parent call ends. The CLI takes, for each
  process, the offset in the middle of the interval that all its edges
  allow, and records half of that interval as the error bound. A process
  with no edge keeps its own clock, and the manifest says that its bound is
  unknown. Edges that allow no offset are named in the output.
- **Format.** A system capsule has its own `format`, from 1, with the read
  rule of a capture (decision 223). Each operation in it keeps the capture
  format (format 2 today). The general model reads it as one stream of
  entry events for each process (decision 361).

### The `reproit <system id>` command

There is no seventh command (decision 385). A system ID is `y-`, then
digits and hex characters, so it has the ID form of "Commands" and never
equals a command name.

- `reproit <system id>` prints the cross-service timeline and the causal
  chain of the trace tree.
- It walks back from the failure along the chain. It compares each link
  (one service and route) with its baseline: the same route in the seconds
  of the ring before the window. It names the first link in time that left
  normal behavior: its p99 latency, its failure rate, or its pool waits.
- Each operation in the bundle has a capture ID and replays with
  `reproit <id>`. The output prints that command for each link.
- `reproit bugs --systems` lists system capsules. `reproit remove <system
  id>` deletes the trigger, the parts, and their subject index entries.
  `keep` takes only a capture ID. `reproit mcp` serves the same actions.

### Privacy

Every part has the masking and sealing of every capture (see "Privacy").
The route names in the summaries are masked as request paths. The trigger
holds only the fields above. Each part indexes its subjects, so `remove
--subject` deletes it.

### Open questions

These are not decisions.

1. Should an SDK add `traceparent` to outbound calls when the app has no
   tracing? It would change the recorded shape of each call.
2. Should the trigger dedupe across two periods with one rule that has no
   race between two writers at the period border?
3. Must each replica poll, or can one process per host or per service hold
   a lease? Each LIST costs, and 10 s is 8,640 calls per process per day.
4. What is "normal behavior" for a link: which latency and failure rate
   thresholds, and how many seconds of baseline?
5. Should the ring keep per-route latency histograms? Today it keeps only
   the largest latency per route and one histogram for the process.
6. Express names a route only at the end of a request, so an unsampled
   Express request may carry its raw path. Should the ring turn digit
   segments into `*`, as the success path does?
7. Should a crashed process keep its ring, through a sealed record in the
   journal or a small file of its own?
8. Should queue depth also count a message broker queue, for job workers?
9. Who writes the service map in hosted Cloud, and how long is it kept?
10. Can the core size limit hold the ring (decision 386)?

## Storage and retention

- Raw captures stay in the sink, or in `.reproit/captures/` (ignored by git)
  when no sink is set.
- A capture expires after `[sink] retention_days`, default 30, at most 365.
  The sink deletes it, not a command:
  - The `subjects/` index expires with the captures, so no index object
    outlives its capture (decision 242).
  - `s3` and `gcs`: `init` sets a bucket lifecycle rule for `captures/` and
    one for `subjects/`. It replaces the rules of an older `init`, also
    the rule that kept `subjects/` for 365 days. It does not replace a rule
    that Repro It did not write. It prints the rule to merge instead.
  - `azure`: `init` prints the rule and the `az storage account
    management-policy create` command, because a lifecycle policy needs
    Azure Resource Manager access.
  - `dir` and `.reproit/captures/`: the SDK deletes expired captures and
    index objects at each start, on its own thread, and removes empty subject
    folders. It reads the capture time from the capture ID.
- A kept check in `reproit/kept/<id>.json` stays until it is removed.

## Configuration

`init` writes `reproit.toml`. For a Rust app:

```toml
[app]
build = "cargo build"
start = "./target/debug/todo"

[sink]
url = "s3://acme-captures/todo"
public_key = "age1pq1..."

[redact]
fields = ["$.email", "$.password", "$.token"]

[capture]
required = true
```

Other keys:

| Section | Keys |
|---|---|
| `[sink]` | `endpoint`, `region`, `retention_days` |
| `[record]` | `sample` |
| `[capture]` | `error_logs`, `journal_mib`, `required` |
| `[redact]` | `headers`, `keep_env`, `keep`, `keep_bodies`, `app_logs` |
| `[compare]` | `ignore` |
| `[check]` | `block` |
| `[seeded]` | `migrate`, `postgres`, `redis`, `mongodb` |
| `[system]` | `service`, `services`, `window_s` (design only, see "System capsules") |

For Node.js, `init` reads the start command from `package.json`
(`scripts.start`, then `main`). It never guesses a path.

Environment variables:

| Variable | Where | Use |
|---|---|---|
| `REPROIT_REDACT_KEY` | Server | Stable masks for a deployment |
| `REPROIT_REDACT_KEY_FILE` | Server, developer | A file that holds the mask key, in place of `REPROIT_REDACT_KEY` |
| `REPROIT_PRIVATE_KEY` | CI, developer | Opens sealed captures. Without it, the CLI reads the key file |
| `REPROIT_REVISION` | Build or server | The revision, when the build does not embed it |
| `REPROIT_MODE` | Server | `off` turns the SDK off, also with `[capture] required` |
| `REPROIT_JOURNAL_DIR` | Server | Journal and spool directory |
| `REPROIT_CONFIG` | Any | Path of `reproit.toml` |
| `REPROIT_DEBUGGER` | Developer | Debugger command for `reproit <id> --debugger` |
| `REPROIT_SEEDED_POSTGRES_BIN`, `REPROIT_SEEDED_REDIS_SERVER`, `REPROIT_SEEDED_MONGODB_BIN` | Developer, CI | Seeded servers without Docker |
| `REPROIT_MEMORY_CGROUP` | Tests only | A cgroup directory to watch. Production finds its own cgroup |
| `REPROIT_REPLAY_MEMORY_LIMIT` | Replay, set by the CLI | The recorded memory limit of a crash capture, in bytes |
| `REPROIT_TEST_POSTGRES_URL`, `REPROIT_TEST_MYSQL_URL`, `REPROIT_TEST_MONGODB_URL`, `REPROIT_TEST_REDIS_URL` | Tests only | A shared server for the TypeScript tests, in place of a Docker container |

## Replay

1. The CLI runs the build command, then starts the app with
   `REPROIT_MODE=replay`, a socket path, and a one-time token, and for a
   crash capture the recorded memory limit. The app gets a minimal
   environment: `PATH`, `HOME`, the temp and locale variables, and the
   Windows system variables.
2. The SDK opens two connections to the socket: an effects channel and a
   control channel. The app opens no other socket, except the `sqlx` row
   server of "Rust SDK", which only the app itself reaches. `serve` and
   `TcpListener::bind` bind nothing in replay. A `tokio::net::TcpListener`
   that the app bound itself gets no request in replay. The CLI sends each
   recorded request over the control channel, and the app handles it
   in-process.
3. The engine serves the startup operation, then the prefix, then the
   target.
4. Each hooked call is matched by kind and `call_key`. Ties go by recorded
   order. In TypeScript, completions are delivered in recorded order.
5. Timers are virtual. A timer matches a recording with the same delay and
   fires at once, in recorded order. A timer with no recording never fires,
   except in a crash target with a pending call ("Crashes").
6. Migrations at startup are no-ops, because the database is replayed.
7. A call with no recording stops replay with `diverged`. The output names
   the call kind, the target, and the `call_key`, and prints the
   `--answer` command for it. The live system is never used. An env read
   is the exception of "Answers", and a call past the end of the recording
   of a crash target is the exception of "Crashes". After ended prefix
   operations (item 8) the output names the call that decided the verdict:
   the target's own call, else the call where the first ended operation
   diverged. A call of an ended operation is never named as the place where
   seeded replay first left the recording (decision 264).
8. A divergence in the prefix ends only that operation, in strict and in
   seeded replay. Then only `still_fails`, `same`, and `fixed` stand, and
   any other result becomes `diverged`. The proof step then reads a
   `fixed` (see "Baselines").
9. A child operation is replayed with its parent when the capture holds it.
10. The startup adds routes, middleware, and log lines, and frameworks read
    the clock and randomness for each (decision 260). In the startup, a clock
    read takes only a recording of its source, and a random draw only one of
    its API and length. A new clock read repeats the latest value of that
    clock in the startup. A new random draw gets bytes from a seed: the
    capture ID and the place of the read, so each replay gives the same
    bytes. A draw over 64 KiB, or a clock that the startup never read, still
    diverges. The verdict detail counts these reads. A new read in a prefix
    or target operation still diverges, except as "Crashes" and "Seeded
    replay" say.

### Answers

A fix can make a call that the capture never recorded, such as a new
payment call. `reproit <id>` and `keep` take `--answer <call_key> <file>` to give its
result.

- The file is `{"ok": ...}` or `{"error": ...}`. HTTP needs a status from
  100 to 599. An environment read takes `{"value"}`, `not_present`, or
  `not_unicode`. A database read in seeded replay takes rows with the
  primary key. A MongoDB read takes `{"ok": {"documents": [...]}}`, the
  documents that it returns, each with its `_id` (decision 268). Values are
  in the form that the capture shows, and a masked value stays masked.
  Each field of a document keeps the BSON type class that the capture
  recorded for it in that collection, else `reproit <id>` refuses the answer
  (decision 311).
- When seeded replay stops at a read that found rows or documents, `reproit <id>`
  and `keep` write them to `.reproit/answers/<capture>/sha256-<hex>.json`, the
  call key with a dash, because NTFS reads a colon as a data stream. The
  stop prints the command with that file and says what it assumes: the
  rows that the capture saw and that match the read. Production may have
  had more (decision 293). An SQL read that found no row gets a file with
  no row: "this file says no row of <table> matches. If production had
  one, add it here". The file also holds an `example` row to copy: each
  column that the read returns or filters by, with the value that the
  filter binds (masked as the call is) or null. Replay does not read
  `example`. An answer with no row holds only when the live read finds no
  row that the replay did not make (decision 304).
- A SQL read with a computed column (a `count(*)`, a sum, an expression)
  over a table that the capture read only in part stops at the read, also
  in MySQL. Its answer is the result of the read in production:
  `{"ok": {"rows": [{"customer_count": 1}]}}`. Each row holds each column
  of the live result and no other, and a value that is not null has the
  JSON type of the column. The stop prints the command and the columns.
  The seeded database cannot check such a result, so seeded replay gives
  it to the app as the result of the read, as an http answer is given.
  Strict replay serves it too.
  The SDK takes the call from the capture (`REPROIT_SEEDED_SERVED`), not
  from the seeded server, and its rows are not seed rows. The verdict
  counts the call as answered (decision 314).
- An answer is used only for its call key. It never replaces a call that
  its own operation recorded. A call that only other operations recorded is
  new in this operation and takes an answer, because replay serves an
  operation only from its own recording (decision 272). An invalid,
  duplicate, or unrequested answer is refused. The refusal of an unrequested
  answer names what the deciding replay gave: its verdict, its detail, and
  the call where it stopped, if any (decision 271).
- A write, a cache read, and a new crypto, clock, random, timer, or spawn
  call take no answer.
- The environment belongs to the process (decision 251). An env read that
  its operation did not record takes the value that the capture recorded
  for the same name in another operation, or in an earlier read of the
  same operation. This holds in strict and seeded replay. When there is
  none, the read diverges and takes an answer. When the recorded reads of
  the name give different values, the read diverges and takes no answer:
  an answer for a name that any operation recorded is refused (decision
  272). On another system, the same rule also finds the name of the same
  fact on the recorded system (see "Any system").
- Every verdict lists the answered calls.
- An answer never hides the recorded failure. A `fixed` with answers needs
  the proof of "Proof of a fix" too (decision 259).

### Transport

- The socket is AF_UNIX on all three systems (Windows 10 1803 and later).
  It is the one channel of the app (decision 338).
- Frames are a 4-byte big-endian length, then canonical JSON, at most 1 MiB.
- A seeded stream starts with `hello {token, channel: "seeded", store, sdk,
  version}`, where `store` is `postgres`, `mysql`, `redis`, or `mongodb`.
  Then the connection carries the bytes of the store's own protocol in
  both directions, and the CLI forwards them to the seeded server of that
  store. The CLI writes nothing first. A wrong token, or a store that does
  not run, closes the connection, and the run reports the fault (decision
  183).
- A driver cannot write the hello, so the engine runs one bridge for each
  store in the app process. The driver connects to the bridge as to its
  server: a Unix socket in the replay directory on Linux and macOS (a
  folder with `.s.PGSQL.5432` for Postgres), or a loopback port inside the
  AppContainer on Windows. The bridge opens one channel connection for
  each driver connection, writes the hello, and copies the bytes. Both
  SDKs use the one engine bridge, the Node.js SDK through the addon. A
  bridge serves at most 64 connections at once.

| Direction | Messages |
|---|---|
| SDK to CLI | `hello {token, channel, sdk, version}`, `effect {id, operation_id, seq, kind, call_key, call}`, `turn`, `seeded`, `outcome {operation_id, outcome, handled, peak_memory_bytes}` |
| CLI to SDK | `run {operation}`, `result {id, seq, result}`, `diverged {id, reason}`, `go`, `shutdown` |

### Call key

`call_key` is the SHA-256 of the canonical JSON of the kind and these fields:

| Kind | Fields |
|---|---|
| Database | SQL with whitespace collapsed, parameters, and `system` when it is not Postgres |
| Http | Method, URL with sorted query, sorted headers without the denylist, body digest |
| Cache | Command and arguments |
| Crypto | Operation name, input digest, key digest |
| Env | Variable name |
| Clock, Random, Timer, Spawn | Kind only. Recorded order decides. In the startup, also the source or the API and length (decision 260) |

A masked value enters the key as its mask. A random draw takes the next
recording in order, and the two must have the same length. Another length
means that the code drew in another order, so replay stops with
`diverged` (decision 251).

### Isolation

The engine serves all hooked I/O, so isolation only has to stop an unhooked
call from reaching a real system.

1. **No real secrets.** Every secret environment value is its recorded
   mask. A plain value is its recorded value.
2. **One channel.** The CLI starts the app in a sandbox. The app reaches
   the outside only through the replay channel of the CLI: one AF_UNIX
   socket in the replay directory (decision 338). The effects, the control
   messages, and in seeded replay each connection of a driver to a seeded
   store go through it. The three sandboxes differ only in how they enforce
   this rule:

| Host | Sandbox |
|---|---|
| Linux | A seccomp filter: Unix sockets only, no `io_uring` |
| macOS | A helper applies a `sandbox_init` profile: Unix sockets in the replay directory only |
| Windows | AppContainer with no network capability: the files of the replay directory, and loopback only inside the container |

   The replay directory holds only the channel and the bridges that the
   app itself opens (see "Transport").

None needs privileges. If the sandbox cannot start, the command fails.
`--no-sandbox` is for local debugging, and the result is labeled
`unsandboxed`. CI always uses the sandbox.

### Any system

A capture replays on Linux, macOS, and Windows, whatever system recorded
it (decision 339).

- **The recorded system:** the capture stores `os` (`linux`, `macos`, or
  `windows`), the system of the server that recorded it. A capture with no
  `os` is from an unknown system.
- **One path form:** each path that a capture holds (a stack frame, the
  app frame of a crash, a module) uses `/`. A path in the project is
  relative to the project root. Replay compares paths in this form.
- **One line-ending rule:** replay compares text with `\r\n` and `\n`
  as the same line end. The capture keeps the bytes that the app gave.
- **One name for each env fact:** some variables hold one fact under
  another name on Unix and on Windows: `USER` and `USERNAME`, `HOME` and
  `USERPROFILE`, and `TMPDIR` and `TEMP` or `TMP`. When Windows replays a
  Unix capture, or Unix replays a Windows capture, an env read that the
  capture has no recording of takes the value of the other name, masked or
  not as recorded. The name itself goes first, and `TEMP` before `TMP`. A
  name that is not in this list diverges as before (decision 351).
- **One set of crash kinds:** the end of a process on each system maps to
  the portable kinds of decision 70: a Unix signal name, out of memory, or
  an exit code. A Linux out-of-memory kill, the macOS memory limit, and
  the Windows status `0xC0000017` are all `out_of_memory`, so a capture of
  one replays as the other.
- **A bug of the recorded system:** replay on another system that ends
  without the recorded failure never gives `fixed`. It gives
  `unsupported`, with the reason "the failure did not reproduce on
  <system>. It was recorded on <os>: replay it there". A replay on this
  system that gives `still_fails` writes
  `.reproit/reproduced/<system>/<id>`. After that, the system reproduced
  the bug, and a fix on it is proven as usual.
- **A kept fix:** `.reproit/` is not in git, so the marker stays on one
  machine. A kept check of a fix holds its own proof instead: `proof`,
  with `reproduced`, the system where `keep` saw the recorded failure,
  and `fixed`, the system where the fix passed. `check` of an unedited
  kept check with a proof gives the real verdict on any system, and the
  detail names both systems (decision 343). A kept check with no proof
  keeps the rule above. The marker stays for `reproit <id>` before a `keep`.

### Crashes

- A crash capture stores its kind: `unknown` for a crash found at the next
  start, or out of memory for memory pressure, with the limit and the peak.
- Replay gives `still_fails` when the operation ends with a crash of that
  kind (any crash for `unknown`), and `fixed` when it completes. Any other
  end is `different_failure`. A fix that answers with a deliberate error,
  such as a 503 after a lock timeout, is kept with `keep --expect-failure`
  (see "Compare and verdicts").
- Out of memory: replay applies the recorded memory limit (decision 291).
  The CLI gives the app the limit of a crash capture in
  `REPROIT_REPLAY_MEMORY_LIMIT`. The SDK checks the peak memory of the app
  every 50 ms, and at 90% of the limit it ends the app as the kernel does:
  `SIGKILL`, or the out-of-memory status on Windows. So the unchanged code
  gives `still_fails` on a host with no limit, and a fix that stops at a
  bound is compared as usual. This needs no cgroup, so it works on all
  three systems. An operation that ends with a peak at the recorded limit
  also gives `still_fails`.
- A crash target that runs past the operation timeout names why: the
  recorded limit that replay applied, which the app did not reach, or that
  no limit was recorded.
- A call with a `missing` end (decision 240) never answers. The time to
  the crash is the recorded time from the start of the target to the crash
  or the cancel (its span), and at least the longest `waited_ms`, because a
  call can start long after the target (decision 348). The CLI waits that
  time plus 1 s from the start of the target, and seeded replay holds the
  call as long. An app that still waits then reached the crash, so it gives
  `still_fails`. `reproit <id>` then names the next step: a fix bounds the wait (a
  timeout on the call or on the database server), and its `hint` is
  `reproit keep <id> --expect <status>` with the flags of the run
  (decisions 282 and 303). An app that answers in
  time, for example with a new timeout, is compared as usual. A new timer of the target fires when its
  delay is under the time to the crash that its earlier new timers have not
  spent, so a timeout fires and a retry loop ends.
- A database answers at its deadline (decision 303). Each SDK follows the
  deadlines of each session: `statement_timeout` and `lock_timeout` of
  Postgres (the `pg` config and `options`, `SET`, `SET LOCAL`, `RESET`),
  and `innodb_lock_wait_timeout`, `lock_wait_timeout`, and
  `max_execution_time` of MySQL (`SET`, and the `MAX_EXECUTION_TIME` hint).
  A statement with a `missing` end ends at the first deadline that applies
  to it, after that real time, with the error of the server in the shape
  of the driver: `57014`, `55P03`, MySQL `1205` or `3024`. A server
  default is no deadline here: a recorded wait under it ends at the crash
  first, and a wait past it shows that it did not hold.
- A hook ends a pending call with the client's own timeout and error, as
  the driver does: `pg` `query_timeout`, `mysql2` `timeout`, ioredis
  `commandTimeout`, the node-redis command `timeout`, the Rust `redis`
  response timeout (decision 265), a `fetch` signal, and the `http.request`
  timeout. The `mongodb` hook follows the options that the driver of the
  app applies (decision 332): `timeoutMS` (CSOT, mongodb 6) of the client,
  database, collection, operation, or the session of `withTransaction`,
  with `MongoOperationTimeoutError`, and else `socketTimeoutMS`, with
  `MongoNetworkTimeoutError`, twice for a retryable call outside a
  transaction. The error goes through the operation's own `handleError`.
  From mongodb 7 `timeoutMS` has no effect, so it ends nothing.
  `maxTimeMS` and `wtimeoutMS` are in the command, and
  `waitQueueTimeoutMS` bounds only the wait for a pooled connection, which
  a pending call already has. A fix that changes the call runs seeded
  replay.
- The MongoDB hook of Node.js gives each served command to the session of
  the driver as the connection does: at the send (`applySession`, where
  mongodb 6 starts a transaction) and at the reply. So the transaction
  state moves on, the driver sends the recorded `abortTransaction` or
  `commitTransaction`, and replay reaches it (decisions 328 and 333).
- A MongoDB command that a client timeout ended leaves its session stalled
  in replay (decision 332): the server never answered it. A later command of
  that session, such as the abort that `withTransaction` sends, waits too,
  and only its own timeout ends it. A pending command goes to the session
  at its send too, as a served one does. A server deadline is an answer, so
  it stalls nothing.
- A crash target whose headers name a body length, and whose recording
  holds no byte of the body, ended before the body came (an OOM kill
  under load). Replay sends the headers with the recorded length and no
  body, and does not end the request, as the app saw it. The target waited
  from its start to the crash, so the CLI waits that long plus 1 s, as for
  a call with a `missing` end. A fix that refuses the body from its length
  is compared as usual (decision 328). The Rust SDK reads the whole body
  before an operation starts, so only Node.js gives such a capture.
- A fix runs past the crash, where nothing was recorded. In the target of a
  crash, a new clock read repeats the latest recorded value of that clock in
  the target, else in the capture (decision 255).
- The recording of a crash target can end before the crash: the journal
  lost its tail, a call started less than one alive tick (100 ms) before
  the kill, or a memory pressure capture holds the request only up to the
  report (decision 266). In a target with no `missing` end, after the last
  recorded effect, the first call that replay cannot serve is the crash.
  So the unchanged app gives `still_fails`.
- Both are one end of replay, `AtCrash`: replay reached the point where the
  recording of the crash target ends (decision 279). Its verdict is
  `still_fails`, whatever kind of crash production had. `Exited` is only a
  process that really ended in replay, with the kind it ended as.
  - A new call before that point still diverges, and an answer fills it
    in. An answer never fills in a call after that point.
  - Strict replay leaves a database or cache call after that point to
    seeded replay. Seeded replay runs it live, and a live call uses up its
    recording.
  - A new env read that no operation recorded is the crash after that
    point too, and diverges before it (decision 333).
  - In seeded replay, a prefix operation that diverges ends only itself,
    also when many do (a transaction retry on the seeded server). The
    server keeps the first divergence of each operation, and the target's
    own end decides (decision 333).
  - In seeded replay, a MongoDB call of a capture that holds no MongoDB
    call comes from the recording, because no MongoDB starts.
- An operation at the effect limit replays up to its cut (decision 306).
  A call is past the cut when the app used every recorded effect of the
  operation that ended, or made a recorded call once more than recorded.
  A call with no end can have started after the cut, so it does not mark
  the cut. Past the cut, no call of the operation gets an answer, also a
  timer or a clock read. In a crash target that is the crash
  point, `AtCrash`, and `reproit <id>` names the next step as for a call with no end
  (decision 282). In any other operation the end is `PastCut`, and the
  verdict is `incomplete`. A replay that ends before the cut has the usual
  verdict, so a fix that bounds a retry loop can be proven.

## Compare and verdicts

| Label | Results |
|---|---|
| Failure | `fixed`, `still_fails`, `different_failure`, `diverged`, `incomplete`, `unsupported`, `stale` |
| Success | `same`, `changed`, `diverged`, `incomplete`, `unsupported`, `stale` |

A check holds what replay must give, `expect` in the capture (decision
281). Each verdict is a fixed function of the replay result and it. A
stated outcome (`kept` or `status`) decides first: replay that gives it
passes, with its error log, as `same` when it is the recorded outcome and
else as `fixed`. Only then does the recorded failure give `still_fails`
(decision 305). An error log that stays is part of the stated outcome:

- `recorded` (the default): a success expects its `expected` outcome. A
  failure expects any end but the recorded failure.
- `kept`: the `expected` outcome that `keep` stored. It is the outcome of
  a proven fix, or a failure that `--expect-failure` pinned. A kept
  success never meets a replay that is a failure.
- `status`: the status that `keep --expect <status>` stated. The recorded
  outcome is the bug, also for a success, such as a wrong 404. The status
  gives `fixed`, also with the recorded error log. The recorded failure
  gives `still_fails`, another failure gives `different_failure`, and
  another response gives `changed`. A `fixed` needs a proof, as a failure
  does. A status that is the recorded outcome (a 201 with an error log
  that the team states is correct) gives `same`, and `keep` stores it.
- `reproit <id>` names the next step when a replay gives `still_fails` with a new
  status and the same error log: "the status is now 503 and the error log
  stayed. If both are now correct", then `reproit keep <id> --expect 503`
  with the flags of the run. A refused `keep` names it too (decision 305).

`diverged` and `incomplete` always fail `check`, because they prove
nothing. `unsupported` fails `check` only when `[check] block` lists it,
because a capture that replay cannot run (a stream, or
a bug of another system) says nothing about the fix.

- Each verdict says how it was proven: `fixed (recorded)`, `fixed (seeded)`,
  or `fixed (2 answered calls: <names>)`, and they combine. `--json` gives
  the bare label in `verdict`, with `seeded` and `answered` beside it.
- Compare skips `date`, `connection`, `keep-alive`, `transfer-encoding`,
  `content-length`, `etag`, and credential headers. `[compare] ignore`
  lists more JSON paths and headers.
- A mask matches any string unless the capture's `mask_key` is the key that
  replay has. Then masks compare exactly.
- `keep` on a `changed` success accepts the new outcome. `keep` on a `fixed`
  failure stores the new outcome too, so a later wrong success is
  `changed`. Both store `kept`.
- `keep --expect-failure` on a `different_failure` that ends in a response
  stores that failure as expected (decision 269). The check pins it: replay
  gives `fixed` only while the outcome has the same status and the same
  error identity, or none. The recorded failure gives `still_fails` first,
  so a pin never passes the bug. Another failure is `different_failure`, a
  success is `changed`. The verdict reads `fixed (expected failure: status
  503, recorded)`, and `check --json` has `expected` (`failure: status
  503`). `keep` refuses
  the flag for any other verdict, and before a `still_fails` proof of the
  same input. `reproit <id>` prints the command on a `different_failure` with that
  proof.
- A success baseline records current behavior, not correct behavior. A
  success that was always wrong needs an assertion, or `keep --expect
  <status>`: the verdict reads `still_fails (expected status 200,
  recorded)` until the fix.
- A check passes only when its failures stay `fixed` and its successes stay
  `same`. A failure with a stated outcome that is the recorded one stays
  `same` (decision 305).
- A failure is `fixed` only after its replay still failed. See "Proof of a
  fix".

### Proof of a fix

Replay gives the app masked inputs, seeded state, and answered calls, and
it ends prefix operations that diverge. Each can change the path of the
app. So a `fixed` can come from replay and not from a fix: the code that
has the bug can replay as `fixed`. A failure is `fixed` only after a replay
of the same capture gave `still_fails` (decision 259, which joins decisions
252 and 254).

- **The proof.** `reproit <id>`, `keep`, `check`, and a port write a proof for each
  `still_fails` of their deciding replay to `.reproit/proofs/<capture id>`.
  A proof is one line of two SHA-256 digests. The first is the input: the
  capture as replay starts it, after `--set` and `--route` and without the
  answers, which a fix can need. The second is the replay: strict or
  seeded, and the operation and call key where each ended prefix operation
  diverged.
- **The record.** The file keeps the newest 32 proofs, at most 16 KiB, and
  is written atomically. A file that is not a record stops the command.
  The CLI reads and writes it in one module (`crates/cli/src/proof.rs`).
- **No ended prefix operations.** A `fixed` needs a proof with the same
  input, from any replay kind. Without one, it becomes `incomplete`, and the
  detail tells the user to replay the code that has the bug first. This
  applies to each failure kind: a status, a panic or exception, an error
  log, and a crash.
- **Ended prefix operations.** An ended operation can leave state that
  decides the target. So the proof step reads the `fixed` that `compare`
  gave once, and never compares again (decision 280). It is `fixed` when a proof has the same input and the same
  replay: only the code changed between the two replays. The detail names
  the ended operations. Without that proof the result stays `diverged`, and
  the detail says to replay the capture on the code before the fix. Each
  seeded run is read on its own.
- **Kept checks.** An unedited kept check of a failure needs no proof for a
  plain `fixed`, because `keep` stored it only when its replay still failed.
  After ended prefix operations it needs the proof as any capture does. A
  kept fixed check compares with its kept outcome, so it needs no proof,
  and the same outcome after ended prefix operations stands as `same` does.
  A pinned failure check is the same.
- **Pinned failures.** `keep --expect-failure` needs a proof of the same
  input, from any replay kind, also for a kept check. The flag never skips
  the proof.
- **The proof in a kept check.** When `keep` or a port holds a `fixed`,
  the check stores `proof`: `reproduced` and `fixed` (decision 343).
  `reproduced` is this system when a proof of the same input is in
  `.reproit/proofs/` or this system has its `.reproit/reproduced/` marker.
  Else it is the `reproduced` of the unedited kept check that `keep`
  replaces. `fixed` is this system. A check that `keep` holds as
  `still_fails` or `same`, or a fix with no system that reproduced it,
  stores no proof. The proof is not part of the input digest.
- **Trust.** The proof is in a committed file, so anyone can edit it.
  The expected outcome is in the same file, so the proof has the trust
  of the check. Review sees it with the other stored fields. There is no
  signature.

### Stale checks

After an API rework, some kept checks no longer apply.

- `stale`: a 404 or 405 that the app did not handle as an error, or a 400 or
  422 where the check expects a 2xx or 3xx.
- `[check] block` lists the other results that fail `check`. Default:
  `still_fails`, `different_failure`, `changed`. `stale` is a warning until it lasts 50 commits, then it fails until the
  check is ported or removed with `reproit remove <id> --reason`.
- Porting: `keep <id>` takes `--route` (rename a path prefix in every
  recorded request), `--set <pointer>=<value>` (change one value), and
  `--answer`. The check stores the masks of the old values, never the
  values. A ported check is not shrunk. `keep` refuses to port a
  `different_failure` or `unsupported` result.

## Seeded replay

Strict replay serves only recorded calls. A fix for a logic bug (an atomic
update for a race, a cache invalidation) changes the database calls, so
strict replay cannot prove it. Seeded replay runs the code against a real
temporary database that holds the recorded state.

- **When:** `reproit <id>`, `keep`, and `check` use seeded replay when a database or
  cache call has no recording. `--seeded` forces it. A new call of any
  other kind stays `diverged`.
- **Stores:** seeded replay starts only the stores that the capture used
  (decision 320). The CLI finds them in the calls of the capture: one SQL
  store (Postgres or MySQL), Redis, and MongoDB. It starts, waits for,
  checks, resets, relays, and seeds only these, and it gives the app the
  env variables of only these. A capture with no store call starts none.
  The ready error names only the stores that did not start. When a fix
  makes the first call of a store that the capture did not use, seeded
  replay starts again with that store too, at most once for each store.
- **Servers:** a temporary Postgres (`postgres:<major>-alpine`, default 17)
  or MySQL (`mysql:8.4`, decision 227), Redis (`redis:7-alpine`), and
  MongoDB (`mongo:8`, or `mongo:7` when MongoDB 8 ends at once, as on
  Linux 6.19 to 7.0.13 in Docker Desktop for macOS), each when the capture
  used it. They run through Docker or Podman when available, else from
  the binaries in `[seeded] postgres` (needs `initdb`, `postgres`, `psql`,
  `pg_ctl`) or `[seeded] mysql` (needs `mysqld`, `mysql`, `mysqldump`,
  `mysqladmin`), `redis`, and `mongodb` (needs `mongod` and `mongosh`).
  Only the binaries of the stores used are necessary, and the error names
  only those. `[seeded] migrate` runs only when a SQL store or MongoDB
  runs. It gets `DATABASE_URL` only when a SQL store runs and
  `MONGODB_URL` only when MongoDB runs. Each run gets fresh databases, an
  empty Redis and MongoDB, and a fresh app. With containers the servers are
  shared (see "Shared servers"). A run's own container is removed with its
  anonymous volumes (`rm -f -v`, decision 271). Each container keeps its
  data folder in memory (`--tmpfs`, at most 2 GiB), so no seeded value
  reaches the disk. The first start of MySQL writes a new data folder with
  many syncs, which made it start in 40 s on the disk of a Docker Desktop
  VM on Windows. Seeded replay runs on all three systems (decision 338).
- **Shared servers** (decision 349): a container start is slow (MySQL
  about 22 s on Windows), so a run leases a server that runs on. A server
  is shared for one kind: its store, its image and options, the route,
  the endpoint, this host, the user, and the temporary folder. A server of another kind, such as
  another Postgres major, is never reused.
  - **SQL:** one Postgres or MySQL serves at most 32 runs at once. A run
    holds a slot, and its databases are `s<slot>_seed_template` and
    `s<slot>_run<n>`. The app gets that name in
    `REPROIT_SEEDED_DATABASE`, as it got `run<n>` before, whatever its URL
    says. Each run creates its template, runs `[seeded] migrate` into it,
    and copies it for each seeded run. The copy of a run drops the copy
    before it, so a slot holds at most two databases. The holds lock only
    in the run's database: the Postgres advisory lock and the MySQL user
    lock `reproit_pending_<database>` are checked in that database only.
  - **Redis and MongoDB:** their holds (`CLIENT PAUSE`, the global write
    lock) and their names (the app picks the MongoDB databases and the
    Redis index) are server-wide. So a Redis or MongoDB serves one run at
    a time, and up to 8 of each kind run. The lease empties it: Redis
    loses its keys, scripts, functions, and pause, and MongoDB every
    database of the app.
  - **Slots:** a slot is a lock file in `reproit-seeded-s-<key>-<n>` in
    the temporary folder. The system frees the lock of a run that was
    killed. A child process shares the open locks of the CLI until it runs
    its program, so a freed lock can seem in use for a moment, never the
    reverse. A run that finds every slot in use waits for a free slot, at
    most 5 minutes, and then fails with an error that names the slots and
    the wait. It never starts its own container, so the servers on one
    engine stay within the pool (decision 350). One lock lets one run start
    a server, and the next run waits for it and then uses that server.
  - **Leftovers:** when it starts, a run drops the databases of its own
    slot and of each slot that no run holds, after it ends their sessions
    (a hold of a killed CLI). At its end it drops its databases, or
    empties its Redis or MongoDB, and frees its slot.
  - **Idle stop:** each command of the CLI in the container writes a
    marker. A watcher in the container stops the server after 15 minutes
    with no marker, and the server goes with its container. The time
    counts from the last marker. Before the first marker, the server also
    has the ready limit (60 s), so a slow first `docker exec` cannot stop a
    server that no run used yet. A run that finds no running server starts
    a new one. A Redis or SQL server whose container stops before it is
    ready fails the run at once with the reason, as MongoDB does.
  - **Logs:** a shared server keeps its log until it stops. Postgres logs
    no error (`log_min_messages=log`), whose detail can hold a value, and
    MongoDB logs no slow query, which holds its filter.
  - **Routes:** each route of decision 340 uses the same model. On `Mount`
    the socket folders are in the slot folder and the servers run as the
    CLI's user. On `Publish` (Docker Desktop, rootless Docker, and Podman)
    the CLI reads the published port of the shared container. On `Exec` the
    relay runs in the shared container.
  - **Not shared:** the `[seeded]` binaries run as child processes of the
    CLI and start in about a second, so each run starts its own. Strict
    replay starts no server.
- **Docker endpoint:** the CLI uses the endpoint of `DOCKER_HOST`, else
  of the current context, as `docker` does, so rootless Docker, Podman,
  and a remote daemon work (decision 340). Podman uses `CONTAINER_HOST`,
  else its local socket. The CLI picks the first of `docker` and `podman`
  whose `version` reaches its server.
  - A local endpoint (`unix://`, `npipe://`, or `tcp://` to loopback): on
    Linux with a rootful daemon, the CLI forwards each stream to the socket
    folder that it mounts. Elsewhere, and with rootless Docker or Podman,
    whose server user cannot write the CLI's folder, it forwards to the
    loopback port that the daemon publishes.
  - A remote endpoint (`ssh://`, or `tcp://` to another host): a published
    port is on the loopback of that host. So the CLI forwards each stream
    through `docker exec -i` of a relay into the container of the store,
    to the server's port there. The container has no network. The
    endpoint's own credentials apply, and no port opens on a network. The
    relay is Bash `/dev/tcp` in `postgres`, `mysql`, and `mongo`, and
    busybox `nc` in `redis:7-alpine`, with `dd` for each copy. It ends when
    either side ends. The 64-connection limit and the fault of a stream
    that cannot reach its server stay.
  - The SQL, `mongosh`, and `redis-cli` steps of the seed already run
    through `exec -i` in the container, on each endpoint.
  - `[seeded] migrate` gets a loopback port on the CLI's machine that
    forwards in the same way, for the time of migrate.
  - After each server reports ready, the CLI connects to it once through
    its forward (5 s limit), before `[seeded] migrate` or the app runs. A
    failure names the server, its address, the endpoint, and the error.
    On a remote endpoint this check is not the relay: a program in the
    container connects and ends, through `exec` with no input, because
    Docker can keep the input of `exec -i` open (decision 354).
  - The images are named in full (`docker.io/library/...`), because Podman
    resolves a short name only where its registries list allows it.
- **Leftovers:** each seeded container has the labels
  `reproit.seeded.pid` and `reproit.seeded.host`, and each temporary
  folder is named `reproit-seeded-p<pid>-...`. At the start of seeded
  replay the CLI removes the folders, and this host's containers with their
  volumes, whose CLI has ended. One whose CLI runs, or whose PID `ps`
  cannot check, stays, and so does the container of another host on a
  shared daemon. A shared server has no PID label. It stays while it runs,
  and a stopped one goes. With a mounted socket folder, the SQL and Redis
  containers run as the CLI's user (`--user`, Postgres with
  `PGDATA=/tmp/pgdata`), so the CLI can remove the socket files in its
  folders when the run ends (decision 295).
- **Schema:** the app's migrations run at startup, or `[seeded] migrate`
  runs once into a template database. A missing table names
  `[seeded] migrate` in the error.
- **Widened columns:** a mask is longer than most values, so before the
  rows the seed lifts each length limit of a text column (decision 296).
  Postgres `varchar(n)` becomes `varchar`, and `char(n)` becomes `bpchar`,
  so the type and its comparisons stay. MySQL `VARCHAR(n)` and `CHAR(n)`
  under 128 become 128 characters, with the same charset, collation,
  `NULL`, default, and comment. Keys, unique constraints, and indexes stay.
  A read whose MySQL result differs only in the column width gives its
  recorded result. A mask is not a member of an enum, so a MySQL `ENUM`
  or `SET` becomes a `VARCHAR` of the same charset, and a Postgres enum
  becomes `text`. A read of it gives its recorded result when its fields
  differ only in the enum type (decision 297).
- **MySQL:** a capture seeds one SQL system: the system of the first
  Postgres or MySQL call of the target, else of the capture. Calls of the
  other SQL system come from the recording. The app reaches the MySQL
  through the channel (its bridge) as `root` with no
  password, whatever its URL says. MySQL has no template databases, so
  each run copies the template with `mysqldump`. The rules read MySQL text
  in the Postgres form: `?` is `$n`, a backtick name is a quoted name,
  and `LIMIT a, b` is `LIMIT b OFFSET a`. `mysql2` records the source table
  and column of each result column. `sqlx` does not, so the engine reads
  them from a plain one-table `SELECT` (`col`, `t.col`, `*`, `t.*`), and
  any other result column is computed. A one-row insert gives its
  `AUTO_INCREMENT` ID (`last_insert_id` or `insertId`), so the row it made
  is not seeded. A changed read with a refused value is not proven by that
  value, because MySQL compares it as a number. Only a null parameter
  matches no row.
- **MongoDB:** the server is the one node of a replica set, as a hosted
  MongoDB is, so transactions run. The app's driver connects to its bridge
  of the channel, with no TLS and no credentials, whatever its URL says. Before
  each run, and when a run leases the server, the CLI drops every database
  of the app. The app's own index
  setup at startup runs live. `[seeded] migrate` runs once with
  `MONGODB_URL` set to the seeded MongoDB (and `DATABASE_URL` as for
  Postgres). Each run then gets the collections, their options, and the
  indexes that it made.
- **Documents:** the documents that a `find` or `getMore` batch returned,
  an `aggregate` with only `$match`, `$sort`, `$limit`, and `$skip`, and
  the value of a `findAndModify` before its change are upserted by `_id`,
  with the first recorded value of each field and in the app's field order,
  with document validation off. A document that a recorded insert or
  upsert made first is not seeded. A document with no `_id` cannot be
  placed. Documents share the seeded rows limit.
- **Documents read:** a changed MongoDB read (`find`, `aggregate`,
  `count`, `distinct`, `findAndModify`, `update`, `delete`) is proven only
  when its filter names `_id` values of seeded or made documents (one
  value, `$eq`, or `$in`), when it fixes each field of a unique index (one
  value or `$eq`) and each document that it found is a seeded or made
  document (decision 293), or when the capture read the whole collection
  (a `find` with no filter, read to the end). Otherwise the capture is
  `incomplete`, with what to change in the query. A new `find`, or a new
  `aggregate` with only the stages above, also takes the documents that it
  returns as an answer, as a SQL read takes rows (decision 268). Seeded
  replay upserts them by `_id`, as read documents. The read is then proven
  only when its live result holds each answered document, so the seeded
  server checks that the answer matches the filter. It does so only when
  the answer has the types of production: MongoDB matches no value of
  another type class, such as a string `_id` with an ObjectId. So each
  field of an answered document must have a type class that the capture
  recorded for that field of the collection, in an equality filter, an
  inserted document, or a read document. Int32, Long, Double, and
  Decimal128 are one class. Null, arrays, and masked values are not
  checked, and a field that the capture never held takes any type
  (decision 311). An answered document
  with the `_id` of a document that the capture read or made is not
  seeded, so the recorded fields stay. A read of a document that
  only projected reads seeded is `incomplete` unless it asks only for fields
  that were read.
  A changed aggregate with `$lookup`, `$graphLookup`, or `$unionWith`
  is `incomplete`.
- **Rows:** the SDK records the source table and column of each result
  column. Each recorded row is upserted by primary key, with the first
  recorded value, foreign key checks off, and sequences moved past recorded
  IDs. MySQL uses `INSERT ... ON DUPLICATE KEY UPDATE` with
  `FOREIGN_KEY_CHECKS = 0` and strict SQL mode, and moves each
  `AUTO_INCREMENT` past the seeded and made IDs. A column that was not read
  gets its default, or a typed zero when it is `NOT NULL`, or a stand-in when
  a unique key also holds it ("Stand-ins"). A computed column is not seeded.
  `RETURNING` rows are not seeded.
- **Stand-ins** (decisions 319 and 325): where the seed must write a value
  that the capture does not hold, it writes a stand-in. A stand-in is valid
  for the column type, differs for each row or original, and is the same for
  one original, so unique keys, primary keys, and joins hold. An unread
  `NOT NULL` column with no default that a unique key holds gets a counted
  value of its type for each row (`reproit-stand-in-1`, `1`, a UUID, a
  date, an address), never a value that a seeded row holds. A type with no
  such value (a boolean, an enum, JSON, an array) keeps its typed zero. A
  MongoDB document that lacks a field of a unique index (not sparse, not
  partial) gets `reproit-stand-in-` and its `_id` there, because MongoDB
  indexes a missing field as null.
- **Masks in typed columns** (decision 325): a mask is text, so a column
  whose type cannot hold it (a number, a UUID, a date, a time, an address,
  bytes) gets a stand-in in its place. Each such mask gets one number, from
  1 in mask order, past each number whose value a recorded row holds. The
  stand-in is the value of that number in the form of the column: `n`, a
  UUID, a date on 1 July of year 1970 + `n`, a time at noon on that day, an
  address, or bytes. Equal masks are equal originals (a keyed HMAC), so one
  original has one stand-in in every table, and a key and its joined column
  stay equal. The schema keeps its types, its foreign keys, and its order.
  A text column that holds the same mask takes the text of the stand-in.
  A mask in a text column with no such mask stays, because text holds it.
  - The SDK binds the stand-in in place of a masked text parameter of a
    live SQL call, so the column and a cast such as `$1::uuid` take it.
    The CLI writes the stand-ins after the seed to the file that
    `REPROIT_SEEDED_STAND_INS` names. The call that the SDK reports keeps
    the mask, as the capture does.
  - The app reads the stand-in. Where replay compares a live value with
    the recording (the outcome body and the result of a recorded read), a
    stand-in at the place of its own mask reads as that mask. A date or a
    time reads so on its day or a day next to it, because a client in
    another time zone moves it.
- **Keys:** a read row is seeded only when its primary key is known: the read
  selects it, binds it with `column = $n` (`column = ?` in MySQL) in a
  one-table `SELECT`, or finds
  the row by a unique key that a row with the primary key also holds.
  Otherwise the capture is `incomplete`, with what to change in the query.
- **Rows read:** a changed SQL read of a table that the capture read in
  part is proven when its filter binds a unique key of the table to a row
  that the capture read or made (decision 293). A unique key is the primary
  key, a `UNIQUE` constraint, or a unique index of the seeded schema after
  the migration, never a guess from the capture. A one-table `SELECT`,
  `UPDATE`, or `DELETE` binds it with `column = $n` for each column.
  Otherwise the read is `incomplete`. A new read takes the rows that it
  found as an answer (see "Answers"). A new read with a computed column
  over such a table takes its result rows (decision 314). An answered row with the key of a
  recorded row is not seeded. The read is proven only when its live result
  holds each answered row. A row that a live insert of the replay made
  counts as made, by the key that the database gave it: a returned row
  (Postgres `RETURNING`) or the MySQL `last_insert_id`. A MongoDB insert
  makes the `_id` of each document of its command. A recorded read by a
  full unique key that found no row shows that no row has that key, when
  no write that can remove a row started before it. A plain insert removes
  none (decision 304). A Postgres sequence never gives a value that a
  seeded row holds, as MySQL `AUTO_INCREMENT` does not.
- **Cache:** each key whose first command is a read is seeded with its
  recorded value, with no TTL.
- **Other calls:** HTTP, the clock, randomness, the environment, and crypto
  still come from the recording. An extra clock read gets the latest
  recorded value. A new env read gets the value that the capture recorded
  for its name ("Answers").
- **Pending calls** (decisions 240 and 253): when the target starts, the
  CLI holds each call of the target that was pending at the crash. The call
  then waits as in production, and a timeout of a fix ends it. After the
  wait of strict replay the run ends as the recorded crash.
  - A SQL statement of the target with a `missing` end is not sent to the
    seeded server (decision 303). A MongoDB command that no lock below
    holds (`abortTransaction`, `commitTransaction`) is not sent either,
    and only a client timeout ends it (decision 328). `REPROIT_SEEDED_HELD` names it, and the
    SDK ends it at the deadline of its session, as in strict replay. So the
    deadline that a fix sets holds whatever lock the statement waited for,
    also a row lock that the hold below does not make. The holds below
    still hold a statement that the fix changed.
  - Postgres: a session of its own locks each table that the statement
    names, `ACCESS EXCLUSIVE` for a read and `EXCLUSIVE` for a write, so
    reads of the table pass. A lock or statement timeout ends the wait.
  - MySQL: a session of its own runs `LOCK TABLES`, `WRITE` for a read and
    `READ` for a write. The statement waits for the metadata lock, as in
    trial 22. `lock_wait_timeout`, `max_execution_time` (a `SELECT`), or a
    client timeout ends the wait.
  - Redis: a blocking command (`BLPOP`, `BRPOP`, `BLMOVE`, `XREAD BLOCK`,
    `WAIT`) waits for the state, and a list that the capture never read is
    empty in the seeded Redis too. Any other command waited because Redis
    did not answer, so the CLI pauses Redis (`CLIENT PAUSE`): only writes
    when each such command is a write, else all clients. A client command
    timeout ends the wait.
  - MongoDB: the server runs with test commands, and the CLI holds a lock
    with the `sleep` command: a shared lock on the collection when each
    pending call writes to that one collection, else the global write lock,
    because a read takes no collection lock. `maxTimeMS` or a client
    timeout ends the wait.
  - A Redis pause and a MongoDB lock end by themselves 4 s after the wait.
    The wait starts when the CLI sees the MongoDB lock granted, which can
    take up to 60 s, so the lock lasts 60 s longer. The CLI ends both at
    the end of the run, and a reset ends the locks that a killed run left.
    A run whose target is decided when a hold can have ended is
    `incomplete`, never `fixed`, because the held call can have run
    (decision 360). A read that a timeout ended read no row, so it needs
    no seed. A
    statement of the other SQL system comes from the recording, which never
    answers it.
  - `unsupported`: a pending SQL statement that names no table of the
    seeded database (a `BEGIN` that waited for a pool connection).
- **Concurrency:** operations that overlapped run at the same time, and
  their database and cache calls run one at a time. The first run uses the
  order of the recorded replies. Each later run corrects the order from the
  live results. A capture with overlap runs 20 times. The result is `fixed`
  only when every run passes. The recorded wait of a crash target bounds
  only the target. An operation that runs on after it gets the usual
  operation timeout (decision 328).
- **Prefix:** a call without a recording in a prefix operation ends that
  operation, as in strict replay (see "Replay" and "Baselines"). Each
  seeded run is read on its own.
- **Errors:** a run whose server or connection fails is an error, not a
  verdict. Each check reports its own error, and the other checks still run.

To prove a fix for a wrong result with no error:

1. Add an assertion that detects the bug.
2. Capture the bug again, so the capture holds the assertion.
3. `reproit <id>` must give `still_fails (seeded)`. This proves the assertion sees
   the bug.
4. Make the fix. `reproit <id>` must give `fixed (seeded)`. Keep it.

## Fixing a bug

### Root cause

`reproit <capture>` replays the capture, then finds the success of the same route
with the closest path, and prints the first differences: input fields, rows,
and dependency responses. For example: every failure got `discount: null`
from the coupons query, and the success got a number.

- `reproit <error-identity>` (16 hex characters) compares all failures of one
  identity with the successes of the route, with no replay.
- `--no-replay` prints only the differences.
- Masked values compare by mask, so the output shows that values differ, not
  the values.

### Debugging

| Tool | Command |
|---|---|
| Debugger | `reproit <id> --debugger`: `lldb` (macOS), `gdb` (Linux), `cdb` (Windows), or `REPROIT_DEBUGGER`. Node.js uses `node --inspect` and runs with no sandbox |
| Reverse debugging | `reproit <id> --rr`, Linux only |
| Perturbation | `reproit <id> --set <pointer>=<value>` changes one value before replay, such as a row or the clock |
| Unrecorded call | `reproit <id> --answer <call_key> <file>` |
| Logging | Add prints and rerun. Any change works while the dependency calls stay the same |

The printed `reproit <id>` and `keep` commands quote for a POSIX shell.

### Keep

- Shrinks the capture: delta debugging removes prefix operations, then JSON
  input fields. A step is kept only when replay gives the same result.
  Operations that overlap the target stay. `--no-minimize` skips this.
  Seeded and ported checks are not shrunk.
- Uses the same strict-then-seeded rule as `check`.
- Refuses a success whose route, status, and call kinds match a kept
  success, and names that check.
- `--expect-failure` keeps a proven `different_failure` response as the
  expected outcome (see "Compare and verdicts"). `--expect <status>`
  keeps the check with that status as expected, so the recorded outcome
  is the bug (decision 281). The two flags do not go together.
- Applies the rules in "Kept checks".

### Check

- Runs every kept check in `reproit/kept/`. It needs no sink, credentials,
  or key. Seeded checks need Docker, Podman, or the seeded binaries.
- Exit 0 when all pass, 1 when a check fails, 2 when a check could not run.
- With no IDs and no kept checks, `check` exits 2 and prints `no kept
  checks in <dir>`, the directory it read. An empty run proves nothing, so
  it must not look green in CI. `check --seeded` and the MCP `check` tool
  give the same error (decision 229).

## Setup

### init

- **Rust:** `init` edits the code to the `reproit::` replacements, adds the
  layer, `reproit::init!()`, `build.rs`, and `clippy.toml`. It finds each
  call from the spans that the clippy ban list reports, so the edits are
  complete by the rule CI enforces. It runs at most 8 clippy passes. A call
  whose replacement has another signature is listed for a manual edit. In a
  Cargo workspace it runs clippy on the member. It prints the diff and
  applies it only after confirmation (`--yes` to skip, `--dry-run` to only
  print).
- **TypeScript:** `init` adds the `register` import and the middleware right
  after the one statement that creates the app. With none or several, it
  prints the line to add.
- **Keys:** `init` makes the seal key pair and writes the public key. It
  writes the private key to a new key file and prints its path, never the
  key, and writes a new mask key to the mask key file and prints its path,
  never the key. `--json` gives the paths as `key_file` and
  `redact_key_file`. Run again, it changes no key and no file, exits 0, and says
  that the key file of the first run holds the private key, and that
  `--rotate-key` makes a new pair.
- **Capture required:** `init` writes `[capture] required = true` in a new
  `reproit.toml`, so a deploy with capture off fails at start (decision
  256). It does not change an existing file.
- **Sink test:** `init` takes the sink from `--sink`, or asks on a terminal.
  It writes, reads, lists, and deletes one sealed test object, opens it, and
  prints the result of each step. When `init` makes the key pair, it opens
  the object with the new private key, because `REPROIT_PRIVATE_KEY` can
  still hold the key of another project. `--check` opens it with
  `REPROIT_PRIVATE_KEY` or the key file. It sets or prints the lifecycle rule.
- **Questions:** `init` decides once, at start, whether stdin is a
  terminal. Each question (more redact rules, the sink, the Rust edits) takes
  that answer as a parameter, so a test never reads the real stdin.
- **Coverage check:** `init` ends with a check of the lockfile. It lists
  each direct runtime dependency as hooked, hooked outside the tested
  versions (a warning), or not hooked. It lists up to 50 file reads in the
  app source, which replay does not record. It exits 1 when a dependency that
  does I/O is not hooked or a sink step fails. `--check` also exits 1 when
  the mask key in its environment (`REPROIT_REDACT_KEY` or
  `REPROIT_REDACT_KEY_FILE`) is missing or not valid, with the reason of
  the SDK log. It exits 2 when it cannot read the lockfile (pnpm, yarn,
  bun, and npm v1 lockfiles).

### Packaging

- The Rust crate is `reproit`, so the name matches `reproit::` in code.
- `@reproit/sdk` installs only the native binary for its platform, from one
  optional package per platform (Linux x64 and arm64, glibc and musl,
  macOS x64 and arm64, Windows x64). An install never compiles Rust.
- When the SDK cannot find its platform package, it logs one error that
  names the missing package and the fix, and stays off. `init --check`
  fails. The fix is `npm install --save-optional <package>@<version>`, a
  commit of `package.json` and `package-lock.json`, and an install without
  `--omit=optional`. The launcher prints the same error and exits 1.
- With `[capture] required` in `reproit.toml`, a start without the platform
  package fails instead: the SDK prints the line of a required capture with
  the error as its reason, and exits with code 78 (decision 267).
  `REPROIT_MODE=off` still runs the app.
- Every publish has a new version, `0.1.0-dev.<UTC YYYYMMDDHHMMSS>`, chosen
  once per build. A version is never published twice: `registry.sh publish`
  stops before any upload when one of the npm, cargo, or Python versions
  exists. `reproit --version` prints `reproit <version> (build <commit>)`.
  npm, cargo, and the Python registry give the same build.
- A Node.js image runs `npm ci` from the lockfile, with the host
  `node_modules` out of the build context. The README gives the Dockerfile,
  which builds from empty caches on Linux x64 and arm64 (decision 224).
- A Rust image builds in `rust:1-bookworm`, gets the crate through the
  app's `.cargo/config.toml`, and runs in `debian:bookworm-slim` with
  `reproit.toml` copied in. The README gives the Dockerfile, which builds
  from empty caches on Linux x64 and runs with a memory limit (decision 242).
- npm is the one way to get the CLI: `npx -p @reproit/sdk reproit` in a
  Node.js app, and `npm install -g @reproit/sdk` for a Rust app.
  No document tells a user to run `npx reproit`. Without a local bin, that
  form fetches the unscoped `reproit` package, which we do not own. The
  `-p` form resolves only in the `@reproit` scope: it runs the bin of the
  app's `node_modules` when there is one, and else gets the newest
  `@reproit/sdk` from the registry of the scope (decision 310). A Rust app gets the
  `reproit` crate from a cargo registry. `init` adds `reproit = "<version>"`
  with the version of the CLI that runs it, so the crate and the CLI come
  from one build (decision 237).
- Each publish puts the five crates (`reproit-record`,
  `reproit-wire-postgres`, `reproit-wire-mysql`, `reproit-engine`,
  `reproit`) in the cargo registry at the npm version, in the same
  `registry.sh publish` run. Before a release on crates.io, the test
  registry is Kellnr (`examples/registry/crates.sh`), and an app gets the
  crate with a `[patch.crates-io]` entry in its cargo config.
- The README is the complete guide for a new user, at most 300 lines. Its
  "Quickstart" runs with no cloud: `examples/quickstart`, a `dir` sink, and
  one planted bug, through `init`, `bugs`, `reproit <id>`, `keep`, and `check`.
  `examples/quickstart-test.sh` runs it as written, twice in one copy. The
  first request waits up to 30 s for the app to listen, with no error for
  each try.
- Each Rust block of the READMEs compiles as a doctest of the `reproit`
  crate. A test fails when a Rust block is marked `ignore` or the README
  has none (decision 230).

## Agent tools

`reproit mcp` serves `bugs`, `get`, `replay`, `keep`, `check`, and `remove` as
tools. Every command also has `--json`.

## Overhead

- **p99 gate:** the Axum reference app at concurrency 8, the median p99 over
  10 interleaved `off` and `record` rounds. `record` may add at most 5%. Only
  a quiet run counts: load under a fifth of the CPUs and no compiler
  running. The bench waits up to 600 s for quiet and exits 3 when it does
  not get it. The DGX cannot settle this gate: its p99 off is about
  3.6 ms, and the same source gives +4% to +10% there (decisions 189 and
  210). The gate counts on the Mac or on strix, with 30 rounds.
- **Node.js:** the p99 of the same bench is reported, not gated. Express adds
  about 10% p99 on Node.js 26, and more on 22 and 24.
- **Node.js CPU gate:** `examples/bench.sh bench-fastify`, a Fastify checkout
  with Postgres, Redis, and two outbound HTTP calls per request at sample
  1.0. `record` may add at most 150 us of CPU per request over `off`: the
  median of the paired round differences of 30 rounds, after 5,000
  warmup requests, where both modes reach their steady state (decisions
  209 and 330). After each round, `POST /orders` (the write of the trial
  apps) at concurrency 24 may lose at most 30% of the peak of `off`
  (decision 326).
- **Log lines:** each change to log masking reports the CPU per log line
  (decision 257). The DGX, Node.js v24.11.1, a release addon, pino to a
  stream that drops the bytes, 200,000 lines after 20,000 warmup lines,
  the median of 3 runs: a line with no hit costs 1.67 us against 0.64 us
  with no hooks (+1.0 us), and a line with an email 6.72 us against
  0.69 us (+6.0 us). The engine alone (release, the DGX): 0.81 us for a
  pino line with no hit, 0.49 us for a fmt text line with no hit, 3.6 us
  for a pino line with an email, and 6.3 us for a text line with an email,
  a password, and a phone number. The `sqlx` DEBUG line of `todo-axum`
  costs 0.83 us there, but about 5 us in the app with cold caches, and
  `todo-axum` writes one for about each request: 7 us of record CPU per
  request on the DGX (decision 262).
- **A bench that records:** `examples/bench.sh` fails when a record start
  logs `record mode is off`, or when the record rounds made no capture that
  opens. A copy without git needs `REPROIT_REVISION`.
- **Throughput at saturation:** `examples/bench.sh` also loads each warm app
  at concurrency 24 and prints the median requests per second of both
  modes (decision 258). With `SAT_GATE_PERCENT`, record mode may lower it
  by at most that many percent: the median of the paired losses of the
  rounds. `bench-fastify` sets 30 (decision 326). A Node.js app has one
  event loop, so work that record mode does on it lowers the peak more
  than the CPU per request shows. Redaction and the seal of the crash
  journal run on the journal thread, not on the event loop.
- **Node.js record cost at saturation** (decision 326): the cost is CPU on
  the event loop, with no blocking. The largest parts are the
  `JSON.stringify` of the journal records, the effect hooks, and the async
  hooks of `AsyncLocalStorage` for each promise on Node.js 22. Node.js 24
  and later use `AsyncContextFrame`, which costs less. Hooks keep the
  promises per operation low: one `then` for each recorded effect.
- **CPU per request:** each change reports the CPU per request that `record`
  adds over `off`, in both SDKs. A change may add at most 25 us unless a
  decision gives the reason and the owner accepts it.

## Limits

All limits are explicit and tested at the boundary.

| Limit | Value |
|---|---|
| Request or response body | 256 KiB |
| Effects per operation | 1,024 |
| Prefix ring per process | 64 operations, 4 MiB |
| Child operations per capture | 16 |
| Capture file (`CAPTURE_BYTES`) | 8 MiB |
| Wait for overlapping operations (`CAPTURE_WAIT`) | 5 s |
| Upload buffer per process | 16 captures, 32 MiB |
| Upload retries per capture | 3 |
| Upload client | 3 s connect, 30 s request, 5 s metadata, no redirects, 8 MiB per object |
| Success uploads (`SUCCESS_BUDGET`) | 2 per route and status per 60 s |
| Success paths remembered per process | 4,096 |
| Failure captures per error identity | 1 per minute |
| Crash captures per crash group, per journal directory | 1 per minute |
| Crash groups in the crash limit file | 1,024 |
| Route boost after a failure that was not sampled | 10 minutes, 64 routes |
| Journal per process | 256 MiB default, 16 MiB to 16 GiB, at most 1/8 of the cgroup limit, at least 16 MiB |
| Journals read at start | 64 |
| Summary ring (design, see "System capsules") | 900 seconds, 16 routes per second, 1,024 route names, 0.85 MiB |
| Captures uploaded from one journal | 16 |
| Known secrets per journal (`JOURNAL_SECRETS`) | 4,096 |
| Disk spool per directory | 64 MiB |
| Spool and disk retry | 30 s |
| Upload drain on `SIGTERM` | 5 s |
| Memory pressure | 90% of the cgroup limit, polled every 50 ms |
| Node.js journal staging buffer | 4 MiB |
| Node.js journal queue | 8 MiB |
| Pause of the journal thread after it writes | 2 ms |
| Wait for the journal drain on a fatal signal | 1 s |
| JSON text that redaction reads | 256 KiB, 64 levels |
| SQL text read for parameter names | 16 KiB |
| Subjects per capture | 4,096 |
| Captures one `remove --subject` deletes | 100,000 |
| `REPROIT_REDACT_KEY` length | 32 bytes or more |
| `REPROIT_REDACT_KEY_FILE` size | 4,096 bytes |
| Keys in `REPROIT_PRIVATE_KEY` | 16 |
| Capture retention, also for `subjects/` | 30 days default, 365 at most |
| Expired captures and index objects deleted from a `dir` sink at one start | 10,000 |
| Subject folders a `dir` sink reads at one start (`INDEX_FOLDERS`) | 100,000 |
| Function names kept per process (Rust SDK) | 1,024 |
| ID and short text fields | 128 and 1,024 characters |
| Replay frame and MCP request | 1 MiB |
| Replay app start, and each operation | 60 s each |
| Answer file | 1 MiB |
| Kept checks per repository | 10,000 |
| Minimizer replays per capture | 256 |
| Stale commits before a stale check fails | 50 |
| Seeded rows, cache keys, and documents per capture | 10,000 |
| Seeded runs of a capture with overlap | 20 |
| Seeded server ready, and seeded replay per capture | 60 s, 120 s |
| Seeded relay connections | 64 |
| Seeded turn wait while no other call moves (decision 430) | 2 s |
| Differences listed by `reproit <id>` | 20 |
| Fields `reproit <id>` reads from one capture, captures it compares on each side | 4,096, 256 |
| Files `init --check` scans for file reads | 5,000, 1 MiB each, 50 listed |
| `init` code edits | 8 clippy passes, 20,000 files, 4 MiB per file, 30 min per cargo run |

## Known limits

### Capture

- An Express app on a server that `listen` does not start, such as
  `https`, needs the middleware before any body parser. Otherwise the SDK
  warns once, and each capture of a request with a body is `incomplete`.
- `[capture] required` needs `reproit.toml` to state it. A deploy without
  the file, or with a file that is not valid TOML, has no request, and
  `record` mode stays off with its one line.
- A Node.js SDK that cannot load its platform package reads the request
  with a line check, not a TOML parser (decision 267). It finds the
  `[capture]` table, the dotted key, and an inline table. A request in a
  form that it does not know, such as a multi-line inline table, is missed,
  and the app runs with the one error line.
- A crash is lost when the restart gets a new filesystem, or the process
  never starts again. Keep a restart policy and a journal directory that
  survives.
- A crash with no operation in flight (an idle process, a timer outside any
  operation) gives no capture. A crash during startup gives no capture.
- A crash found at the next start has kind `unknown`, with no signal or exit
  code, so replay counts any crash as the same.
- A memory pressure capture needs growth that the 50 ms poll sees. A slow
  leak over many operations does not reproduce from the prefix, and replay
  gives `incomplete`.
- A Node.js capture that is still being encoded when the process exits is
  lost, unless the SDK drains on `SIGTERM`.
- A file read is not recorded. Replay reads the file on the replay machine.
- Default masking (decision 244) masks a value that the app makes from a
  random value and text that is not plain (`note for <uuid>`). The mask
  changes when `keep` gives the random value a fresh one, so `keep` can
  refuse the check. Add a `[redact] keep` rule for such a value.
- A kept check holds no mask key (decision 158). A change in a string that
  the app makes from masked data (`Dear <mask>`) is not seen: compare says
  that a masked value could not be compared. Add a `[redact] keep` rule for
  each such field whose changes a check must see.
- A mask has another length than its value. An app that stores or checks
  the length of a masked value (the size of an upload, a length limit)
  can diverge or take another path in replay. Add a `[redact] keep` or
  `keep_bodies` rule.
- A JWT claim that is not plain (a name or an email) counts as `redacted`
  in the crypto JSON digest. Two tokens that differ only in such a claim
  give the same digest.
- A raw call that bypasses the hooks is not recorded. The result is
  `diverged` or a wrong compare.
- A library that reads an environment variable once, on first use, diverges
  when that first use is outside the capture.
- With `sample` below 1.0, a failure that happens once gives an `incomplete`
  capture, and the prefix holds only sampled operations.
- State older than the ring is not recorded. Replay then gives
  `different_failure` or `diverged`, never a false `fixed`.
- A Rust build with no line tables (the release default) gives no function
  name, so errors group by file. `debug = "line-tables-only"` fixes it.
- A Node.js card number held as a JSON number with 17 to 19 digits loses
  its last digits in JavaScript, and those can stay in clear. Keep cards as
  strings.
- A `mysql2` query or execute with no callback (row events or `.stream()`)
  and a `mysql2` prepared statement are not recorded, and the capture is
  `incomplete`. mysql2 2.x is not hooked.
- A Rust `sqlx` column of a type that `sqlx` does not decode, such as
  `tsvector` or a type of an extension outside the list in the SDK
  section, gives an `incomplete` capture. Types that nest more than 32
  deep are not valid input, and also give `incomplete`.

### Privacy

- A name, a street address, or the last four digits of a card in free text
  is masked only by a field rule.
- The message of an app log line is masked by names and shapes only. A
  name or an address in its words stays, unless the journal knows it from
  a request or the same line has it in a field. A line that does not go
  through a hooked logger is not masked.
- A copy of pino or winston that is resolved before the one import runs is
  not hooked, unless it is the app's own copy or the pino of Fastify's
  logger. An ESM package can import its own copy in the static imports of
  the entry file. A bundle that holds the logger is not hooked either.
- A field rule in JSON text applies by name at any depth, so it can mask
  more than its path. JSON text encoded twice is not read. JSON text over
  256 KiB or 64 levels is masked whole when it holds a rule's key.
- A masked constant in an outbound HTTP text body gives `diverged`.
- A change in a masked response field is not seen when the capture's masks
  come from another key.
- A random value inside a digest (a session ID in signed claims) cannot be
  replaced by `keep`. When the verdict depends on it, `keep` refuses.
- Kept checks in git history are not erased by `remove --subject`.
- A capture or kept check made before decision 241 can hold an email at a
  reserved test domain. The CLI masks it in output, but the file keeps it.
- If every private key for a capture is lost, only bucket tools delete it.
- A MongoDB value that a field rule or the card rule masks comes back as
  the mask string, as in Postgres. A masked cursor ID comes back as a Long
  made from the mask, so `getMore` still runs. A masked `$bigint` of the
  pg hook comes back as the mask string too.

### Replay

- Prefix operations that ran at the same time replay one after another. A
  bug that needs that overlap can give `different_failure`.
- A fix that adds a migration and reads a new column diverges.
- A prefix request whose masked input takes another branch ends at its first
  call without a recording. A fix of the target needs a replay that still
  fails on the code before the fix (decision 259).
- A failure that only one exact input value causes (a name that the app
  compares with a constant) does not replay when the capture masks that
  value. Replay takes another path, so `reproit <id>` never gives `still_fails`, and
  a `fixed` is `incomplete` (decision 259). Add a `[redact] keep` rule for
  the field and capture the bug again.
- A fix by a server timeout in the connection settings (a
  `statement_timeout` in the URL) makes no call, so replay of a pending call
  still gives `still_fails`.
- A memory pressure capture whose target had a pending call ends as the
  recorded crash after the wait, also for a fix that lowers the memory.
- A MongoDB `socketTimeoutMS` in `withTransaction` makes the error
  transient, so the driver runs the callback again. Its new ObjectId was
  never drawn in production, so replay diverges. In production the
  retries go on to the limit of 120 s.
- A kill less than 100 ms (one tick) after a call starts leaves that call
  out of the crash capture, as before decision 240. Replay ends at that
  call as the crash (decision 266). The time from the call to the crash is
  not known, so a timeout of a fix cannot give `fixed` there. A fix that
  makes the call before the last recorded effect, with an answer, can.
- A crash target with no recorded effect ends at its first call that
  replay cannot serve. Such a capture gives `still_fails` for each fix that
  still makes that call.
- New timers of a crash target add up, also when they run at the same time.
  A fix with several timeouts in parallel can give `still_fails`, never a
  false `fixed`.
- A Node.js `pool.connect()` or `getConnection()` that waits for a client
  at the crash is not pending. Its statement is not known yet.
- A fix that adds a clock read in each request, such as a middleware that
  logs the time, diverges in each operation. A new startup read of a clock
  that the startup never read diverges too (decision 260).
- A value that the startup draws and a request sends back, such as an
  instance ID, is seeded in replay, not the recorded value (decision 260).
- SigV4-signed calls recorded on one OS do not match on another, because the
  signed user agent names the OS.
- An app that changes `process.env` or `std::env` while it runs can give a
  new env read the value that the capture recorded before the change.
- `mongodb`: versions before 6.19 are not hooked (`init` says out of
  range). The client `bulkWrite` (MongoDB 8) is not recorded and marks the
  capture `incomplete`. Replay gives the client a stand-in topology with
  the write limits of every supported server. Mongoose uses the hooked
  driver but is not tested. A document key `$keys` is read as the key
  order.

### Seeded replay

- It knows only the rows the capture read. A fix that reads other rows sees
  them as missing. An answer adds rows to one table, which needs a primary
  key, or documents to one MongoDB collection, each with its `_id`. An
  answer is an assumption: replay cannot know that the answered rows or
  documents are all that the read finds in production.
- A write from outside the app during the captured history is not recorded,
  so the seeded state can be wrong. Step 3 of "To prove a fix" catches this.
- A pending SQL call locks its tables from the start of the target. A
  statement of the target before it that uses the same table also waits,
  so a fix that times it out can give `fixed` for an earlier statement.
  Every pending call counts as a wait for a lock, also one that was slow
  for another cause.
- A pending MySQL call waits for a metadata lock. A wait for a row lock in
  production replays as that wait, so a fix with only
  `innodb_lock_wait_timeout` gives `still_fails`, never a false `fixed`.
- A Redis pause holds every Redis call of the run from the start of the
  target, also of an operation that overlaps it. A pending MongoDB read
  holds the global lock, so every MongoDB call of the run waits.
- A race whose calls give equal results in any order, or that needs more
  than 20 runs to correct, can pass every run. `fixed (seeded)` for a race
  is strong evidence, not proof.
- Only `column = $n` in a one-table `SELECT`, `UPDATE`, or `DELETE` binds a
  key. Casts, functions, `IN`, `ANY`, and `OR` bind nothing.
- A stand-in has no relation to its original (decision 325). Masked values
  of a typed column sort by their numbers, not by the originals, and code
  that computes with one (an age from a birth date) gets another result.
  Only a text parameter that is the whole mask gets the stand-in: a mask
  inside SQL text, inside JSON, or in a column of a type with no stand-in
  (a Postgres `time` or `interval`, a MySQL `TIME` or `YEAR`) still
  refuses it. A mask that the capture never held in a typed column has no
  stand-in, so a fix that first writes it to one fails as the database
  would. A stand-in that the app sends in an outbound call matches the
  recorded mask only as other live text does, and a number stand-in does
  not match.
- Seeded columns have no production length limit (decision 296). A live
  write of a value that is too long for production succeeds. A recorded
  write that failed with a value too long (SQLSTATE 22001) makes the replay
  `incomplete` when it runs again, never `fixed`. Postgres does not widen a
  column that a view, a rule, a policy, a trigger, or a generated column
  uses, a column of a partition or child table (its parent widens it), or a
  column of a typed table. MySQL does not widen a column with an `EXTRA`
  attribute, such as an expression default or `ON UPDATE`. A mask can still
  be too long for these columns. A MySQL index of more than six widened
  `utf8mb4` columns is too long. A text with masks inside it can be longer
  than 128 characters. In Postgres, a statement that the app prepared at
  startup and that returns a widened column fails, because its result type
  changed. A seeded enum column sorts and compares as text, so `ORDER BY`
  an enum, a cast to the enum type in a comparison, and the MySQL index of
  an `ENUM` member give other results or fail. A Postgres enum array is
  not widened (decision 297).
- MongoDB: `_id` and the fields of a unique index bind a key. A partial or
  sparse index, `$or`, and a lookup that a recorded read found empty bind
  nothing. A unique read that found nothing is not proven. A server
  error that depends on the MongoDB version can differ, because the
  seeded server is MongoDB 8, or 7 where MongoDB 8 does not start.
- MySQL: a capture seeds one SQL system, so a fix that changes a call of
  the other SQL system in the same capture is not proven. `sqlx` records no
  source table, so only a plain one-table `SELECT` gives seedable rows.
  `mysql2` reads `DATETIME` values in the app's time zone, and the seed
  writes them as recorded. A name with a database (`db.table`) is not
  seeded. A server error that depends on the MySQL version can differ,
  because the seeded server is MySQL 8.4.
- A database or cache outage cannot be replayed.
- Redis Cluster, Sentinel, and `pg-native` are not seeded. A fix that
  makes the first call of the other SQL system diverges, because a capture
  seeds one SQL system.
- With a remote Docker endpoint, each connection of the app to a seeded
  store starts one `docker exec`, and over `ssh://` one SSH connection. A
  pool that opens many connections starts slower. A seeded image that has
  neither Bash nor busybox `nc` has no relay.
- A shared SQL server keeps the objects of the whole server, such as a
  Postgres role or a MySQL user that `[seeded] migrate` makes, so a second
  run that makes it again fails. A `[seeded] migrate` that runs longer than
  the idle time with no other command of the CLI loses its server. A run
  that leases a server in the second when its watcher stops it fails with a
  server error, never a verdict, and the next run starts a new server. A
  database of an ended run that Postgres or MySQL cannot drop, such as one
  with a prepared transaction, makes each later run of that slot fail with
  an error, until the container goes.

### Platforms

- Express 4 is not supported.
- On Windows, only a clean exit drains uploads.
- A Docker container on macOS reaches a service on the Mac through
  `host.docker.internal`.
- A signal sent to a PID 1 process that has no handler is ignored.

### Python

- Calls across threads are not ordered in replay (decision 366).
- `asyncio.wait_for` and other real-time timeouts are not virtual.
- A `random.Random` that the app makes is not hooked. Its values change in
  replay.
- `time.sleep` in replay with no recorded timer is `diverged`.
- Outbound HTTP is recorded only through httpx (decision 409). A call of
  `requests`, `aiohttp`, or `urllib` is not recorded.
- The httpx hook reads each response in full when it arrives, as the
  Node.js fetch hook does. A response that never ends (`text/event-stream`)
  waits forever in record mode.
- asyncpg in replay: a custom `record_class` gives plain `Record` objects.
  A query with arguments in a pool `init` fails in strict replay. A
  statement pending at a crash ends at the call timeout or
  `command_timeout`, not at a server deadline (`statement_timeout`) of its
  session. `get_server_version` and `is_in_transaction` do not give the
  recorded values in strict replay.
- PyMongo: an exhaust cursor is not recorded. A call that waited at the
  crash never ends in replay of the async client and is `diverged` with
  the sync client: the driver's own timeouts are not replayed. BSON
  symbols, `undefined`, and DBPointers come back as a string, null, and a
  DBRef.
- uvicorn workers, reload, and Gunicorn are not supported.
- On Windows the AppContainer of replay reads the project, the virtual
  environment of the app, the real folder of its base interpreter (the
  `home` of `pyvenv.cfg`, which uv names by a link), and each folder that a
  `.pth` file of the environment names (decision 430). uv links each
  package file to its cache with a protected DACL, so a file that inherits
  no grant gets its own read entry (decision 431). A package that
  Python finds in another way, such as `PYTHONPATH` or a user site folder,
  is not readable in replay.
- On Windows uvicorn runs the proactor event loop, and the async mode of
  psycopg needs a selector loop. Such an app starts with `--loop
  asyncio:SelectorEventLoop`, with or without Repro It. Replay always runs
  `ReplayLoop`, a selector loop. On Windows a selector loop has no asyncio
  subprocesses.

## Market order

The order of languages and frameworks (decisions 345 and 371):

1. **Python with FastAPI now.** Phase 1 is the SDK core, FastAPI and
   Starlette, and the six commands (see "Python SDK"). Phase 2 adds
   asyncpg, psycopg with SQLAlchemy, redis-py, httpx, and PyMongo. Phase 3
   adds Flask and Django, with the thread-order limit, and the platform
   wheels in a registry. Each library gets `compat.json` entries, real
   round-trip and seeded tests, and stays inside the adapter budget.
2. **The TypeScript gaps after Python,** in this order: Express 4, the
   default Prisma client (not only `@prisma/adapter-pg`), NestJS on Express
   and on Fastify (tests and a doc page), Mongoose, axios, and Hono.
3. **Rust stays at Axum and `tower`.** It keeps working, and it gets no new
   frameworks.
4. **.NET and Spring are later** (see "Backlog").

## Cloud and business model

Hosted storage is the default, as in Sentry (decision 346).

- `reproit init` connects to hosted Repro It storage by default. A free
  tier has limits on volume and retention, and paid plans go above them.
  The team's own bucket stays an option.
- Captures stay masked, and they are sealed with the customer's key before
  the upload, so the hosted service stores data that it cannot read. A
  hosted agent fix needs the customer to turn it on and to give the key to
  that feature only.
- A minimal hosted sink is a launch requirement: upload, object storage,
  API keys, `reproit login`, and list and pull for `bugs` and `<id>`.
  Triage, the pull request bot, and agent fixes come later.
- This repository holds the client and the client and server contract
  ("Hosted storage contract"). The service is built in the private Cloud
  repository.

Mission (decision 361): make every software bug reproducible, and give
proof for every fix and every reported issue. The general capsule model in
"Product" carries it past web servers. Each new kind of target (queue
workers, CLIs, frontends, desktop and mobile apps) uses the same captures,
kept checks, and storage.

Long-term direction: Repro It is a verification company. It uses production
behavior as evidence that a change is safe. The scope of a change grows in
this order: bug fixes, feature changes, rewrites, dependency replacements,
infrastructure migrations, and cloud exits. Each later product is a new
product on the same captures and kept checks. Examples are full-stack replay
against real replacement dependencies, load replay, and migration
verification. None of them is in scope before the debugging product has
users. Two rules keep that path open now:

- The capture format has a version (see "Record format"). A later replay
  mode must be able to read old captures and kept checks.
- Captures keep the time of each call (`at_us`) and the span of each
  operation, so that a later product can replay load with its real timing.

Migration proof needs many success captures. The current success budget is
small on purpose, for privacy and cost. A migration product needs its own
collection mode that the customer turns on.


### Incident mode

This is a direction (decision 363). It is not built. It needs the hosted
sink.

- **Trigger.** A sudden rise in one failure group (one error identity at
  one place) starts incident mode.
- **Steps.** The service replays the first failing captures, and an agent
  attempts a fix. The fix is proven against the real failing captures and
  against real success captures of the same routes, so it does not cause a
  second outage.
- **Page.** Then the service pages the on-call engineer with the capsule,
  the proposed fix, and the proof. A person decides on the deploy.
- **Before a deploy** (see "Why Repro It exists"), the same replay runs
  against every change: code, config, feature flags, and content or data
  files.
- **Limit.** Outages that come from the interaction between machines need
  distributed capture across services. That is a later direction. Its
  first step is the system capsule (see "System capsules"): when a service
  makes a failure capture, the related services collect the past window,
  and the CLI bundles them. Hosted Cloud can push its triggers later.

### Proof for review comments

This is a direction (decision 362). It is not built. It comes after the
Python SDK.

Every finding that a review tool makes (Claude review, Greptile,
CodeRabbit) comes with a capsule that proves it. The capsule runs on the
base build and on the build of the pull request, and the output shows the
difference.

1. **Authored capsules.** An agent writes a capsule from nothing: the
   request, the starting store state (rows, documents, keys), the answers
   for outside calls, the env values, the clock and random seeds, and an
   expectation.
   - It replays in seeded replay.
   - Each call that has no answer stops with `diverged` and prints its
     `--answer` command, so the agent completes the capsule step by step.
   - It is labeled authored. It is never shown as a production failure.
   - The agent makes and runs it through `reproit mcp`. It is not a
     seventh command.
2. **Expectations by finding type:**
   - **Bug:** the expected status or value.
   - **Security:** an assertion on the response (the status, and data that
     must not appear) and on the effects (calls that the app must not
     make, such as one to an internal address, or SQL that must not run).
   - **Performance:** counts first (database queries, outbound calls,
     response bytes, peak memory). Then CPU time, as the median of repeated
     replays with its spread.
3. **Result.** Base and head side by side, with the difference, for
   example "queries 2 -> 201", "status 401 -> 200", or "CPU 4.1 ms ->
   38 ms, spread 0.3 ms". A capsule that confirms a finding can be kept as a
   check. A capsule that does not confirm a finding disproves it.
4. **Limits in the output.** The output states them each time:
   - One request cannot show a concurrency problem, such as contention or
     pool exhaustion.
   - Replay timing is approximate.
5. **Pull request replay of real captures** comes later, after the hosted
   sink.

Order: after the Python SDK. Authored capsules come first, because they
need no hosted storage.

## Code layout

The code follows the life of a capture:

```text
SDK hook -> engine buffer -> journal -> redact -> sample -> seal -> sink
  -> CLI bugs -> replay (serve, match, timers, seed) -> compare -> keep
```

```text
crates/
  record/        what a capture is: capture, operation, effect, outcome,
                 answer, body, config (reproit.toml), encode, limits
  engine/        buffer, journal/, memory, disk, crash_limit, redact/,
                 sample, sink/ (s3, gcs, azure, dir, upload, spool, seal),
                 serve, matcher, timers, turns, seed/, compare, diff,
                 minimize
  cli/           main, app (build and start), sandbox/, seeded, answer, proof,
                 error, commands/ (init, bugs, replay, keep, check, remove,
                 mcp, and their helpers)
  wire-postgres/ the Postgres wire protocol for replay: value (the codec),
                 types, server
  wire-mysql/    the MySQL wire protocol for replay: column, value,
                 protocol, server, listener
  sdk/           the Rust SDK: mode, layer, function, hooks/ (the
                 sqlx_postgres and sqlx_mysql adapters are in hooks/)
sdk-ts/
  src/           register, engine (N-API), mode, buffer, journal, serve,
                 drift, platform, launch, middleware/, hooks/
  native/        the N-API crate
sdk-py/
  src/           the PyO3 crate (reproit._engine): lib, record, replay
  python/reproit/ register, serve (the runner), asgi, hook (the driver
                 hook point), _mode, _order (completion order), _seeded,
                 hooks/ (clock, rand, env, log), drivers/ (one file each)
  tests/         pytest with the FastAPI fixture app and the real CLI
examples/        todo-axum, todo-express (acceptance tests), todo-fastapi,
                 quickstart
```

Rules:

- Each crate's `lib.rs` starts with a short flow description and declares
  its modules in flow order.
- One concept per file. No `utils` or `common` modules.
- A hook file is named after its library. Each hook keeps its record path
  and its replay path side by side.
- The acceptance tests in `examples/` walk the full flow, from a request to
  a kept check.
- A TypeScript test that needs Postgres, MySQL, MongoDB, or Redis gets the
  server from its `REPROIT_TEST_*_URL` variable, else from a Docker
  container. `sdk-ts/test/servers.ts` holds this logic. Each test file
  makes its own database, database name prefix, or Redis logical database
  on the server, and removes it at the end. A test container carries the
  PID and host name of its test process. The first container of a process
  removes the test containers of the host whose process ended (decision
  278). `examples/test-databases.sh`
  starts the four servers on a host and prints the four variables. A test
  that needs a MongoDB replica set takes `REPROIT_TEST_MONGODB_RS_URL` the
  same way. Windows runs every such test: no test skips for a missing
  server (decision 341). Only a test of a Unix-only mechanism (a POSIX
  signal) skips there.
- Files stay at 1,000 lines or fewer, and functions aim for 70 lines or
  fewer.
- Size: `reproit-record`, `reproit-engine`, and the CLI together stay at or
  under 27,000 lines, counting every line of `src` before a `#[cfg(test)]`
  module and no separate test files. 27,000 is a hard ceiling set by the
  owner (decisions 299, 342, 350, and 352). Feature work runs no size pass. One size
  pass runs at release, and it keeps behavior and does not narrow masking.
  Default masking is core privacy
  and is not cut to fit the ceiling. Each SDK stays at or under 4,000 lines without its
  driver adapters. The Python SDK counts `sdk-py/src` and the package
  without `drivers/`, and each file in `drivers/` is an adapter.
- A driver adapter turns the wire values or the calls of one driver into
  `Call::Database` or `Call::Cache` records, and their seed parts. It is
  its own module or crate, at most 1,000 lines. A wire module holds the
  replay protocol server of one database protocol, with no driver-specific
  code. It is a crate, at most 1,200 lines. Neither counts toward the core
  or SDK budgets (decision 212).
- A seed part of a driver adapter (the engine and CLI modules that seed
  one system, such as `seed/mongodb.rs` and `seeded/mongodb.rs`) is one
  adapter entry in the size check, at most 1,000 lines. A change to the
  shared seed engine counts against the core (decision 228). The MySQL seed
  part is `seed/mysql.rs` with `seed/mysql/` and `seeded/mysql.rs`, the
  entry `seed mysql`. Its dispatch in the shared code counts against the
  core (decision 227).
- `node scripts/size.mjs` checks each budget and exits 1 when one is over.

## Release criteria

A release is ready when all of these pass on the final source:

- The full test suite passes on macOS, Linux, and Windows:
  `cargo nextest run --workspace`, then in `sdk-ts` `npm run build:native`
  and `npm test`. Nextest runs the tests of all binaries at once, each in its
  own process. `.config/nextest.toml` lets at most 4 tests that start
  database containers or seeded servers run at the same time on a local
  engine, and 8 on a remote one (decision 350). On Windows, the
  `remote-docker` profile runs the database tests on a Docker engine on
  Linux (`DOCKER_HOST`), and the `local-docker` profile runs the tests of
  the local engine's own routes on Docker Desktop. The two profiles run at
  the same time, in two `cargo nextest` processes. The
  `REPROIT_TEST_*_URL` servers of `examples/test-databases.sh` can serve
  several runs at once, because each run makes its own databases.
  `cargo test --workspace` runs the same tests, one binary after another, so
  it takes about twice as long. CI runs only the library matrix of
  `compat.yml`, so a person runs the full suite on each system.
- The reference app (Axum and Express, Postgres, Redis, JWT login, argon2
  passwords, a job queue, S3 attachments) replays with no network, database,
  or secrets, on macOS, Linux, and Windows.
- The cross-OS matrix (`examples/matrix.sh`) passes each cell, for each app
  recorded on each system and replayed on each system, strict and seeded:
  the planted bug gives `still_fails`, and `fixed` on the fixed code. Its
  kept check gives `fixed` on each system, by its proof on another system.
  A bug of the recorded system gives `unsupported` that names that system
  on the others (decision 353).
- A failing capture shrinks and still reproduces. A changed success is
  reported until it is kept.
- No masked field appears in a capture, the journal, the spool, or a kept
  check.
- An SDK fault in `record` mode never changes an app response.
- A request that panics, segfaults, gets `SIGKILL`, or runs out of memory
  in a container with a memory limit gives a capture that replays as
  `still_fails`.
- A logged error and a soft assertion each give a failure capture.
- `reproit <id>` names the field that separates the failures from the successes.
- A race fixed with an atomic update and a stale cache fixed with an
  invalidation each go from `still_fails (seeded)` to `fixed (seeded)`.
- A full disk never stops or slows the app.
- `init` makes an existing Axum app, written without Repro It, record
  correctly with no manual edits, and clippy then reports no bypass.
- The p99 gate passes.
- **Stranger check:** in a fresh container with empty npm and cargo
  caches, a new user installs the published packages and runs the README
  quickstart, then `init` on a small app written without Repro It (plain
  `sqlx` tuple decoding, plain Express). No step fails or needs a manual
  edit.
- An independent adoption trial ends with no blocker. A blocker is a
  common real-world case that leaks data or stops capture, replay, keep, or CI.
  A rare case goes to Known limits.

## Status and next work

Steps 1 to 14 are built (see `decisions.md`). The adoption trial after step
14 rejected the release. Next, in order:

1. **Done (decision 195): trial 15 fixes:** unique versions per publish,
   one CLI build, a loud error for a missing platform package, card expiry
   and CVC rules, `sqlx` wrappers that return the library's own row types,
   `init` that keeps existing keys, and a quickstart that waits for the app.
2. **Done (decisions 196 to 202): design changes and trial 15 gaps:** the
   URL scheme selects the sink, emails and phone numbers are subjects, no
   code for data from before release, the test journal key is not
   documented, streams are `unsupported`, every `sqlx` column type, card
   expiry only next to a card, and a quickstart test that starts from the
   committed example.
3. **Done (decisions 212 to 218): step 15, driver adapters:** `mysql2`
   (decision 213) and `mongodb` (decision 214) in TypeScript, and `sqlx`
   MySQL in Rust (decision 215). MongoDB commands get JSON redaction, and
   the SQL parameter rules read the `?` placeholders of MySQL. Adapters and
   wire modules have their own size budget (decision 212).
4. **Done: trial 17** adopted with conditions.
5. **Done (decisions 220 to 225): trial 17 conditions:** person fields
   masked by default, record mode only with a valid `REPROIT_REDACT_KEY`,
   only `.` as a decimal mark for cards, a Node.js Dockerfile in the
   README, the reach of a capture in the privacy text, and a format version
   in each capture and kept check.
6. **Done: trial 18** (Axum, `sqlx`, and MySQL) rejected the release.
7. **Done (decisions 226 to 233): trial 18 fixes:** `sqlx` transactions
   and pooled connections, seeded replay of MySQL (`sqlx` and `mysql2`) and
   MongoDB, `check` fails with no kept checks, `reproit::serve` takes a
   tokio listener and the README Rust code compiles in a test, the Node.js
   journal through a staging buffer so a segfault gives a capture, a
   16 MiB journal floor, and a warning for a private key in the app.
8. Trial 19.

## Backlog

- Open limits of decision 328 (unkept crash and OOM captures):
  - A seeded fix that changes a call that production ended with an error
    (a MongoDB insert with `maxTimeMS` that got LockTimeout) runs the
    call live. The seeded server has no such lock, so the call succeeds,
    and replay diverges at the next call that the recording does not hold
    (trial 52).
  - The replay memory limit applies from the app start. With an 80 MiB
    limit, a debug build of the Node.js addon passed 90% of it at startup
    (peak 92 MB), before the target ran. A release build is not measured
    at that limit. At the 128 MiB limit of trial 41, the release build
    reached the crash, and the debug build did not.
- Round 1 of release loop v3 (decision 322), concerns with no work yet:
  - A seeded query fix in Postgres stopped as `incomplete`, and the
    printed no-row answer did not help, because replay did not stop at
    that call again (trial 48).
  - The Node.js init output names the import but not the Fastify
    `register` call, and a trial first got zero captures (trial 48).
  - A Rust team must add the cargo registry config before `init` (trial
    51). A host CLI cannot reach a MinIO that only Docker DNS names
    (trial 51).
  - Record mode lowered write throughput by 39% to 40% in the Node.js
    trials (48, 52) and by 9% in the Axum trial (51). Decision 326 found
    the cause (CPU on the event loop) and cut it a little. At sample 1.0
    the loss at concurrency 16 is still 38% (Fastify) and 31% (Express).
- Round 1 of release loop v3 (decision 321), open limits of the fixes:
  - The seed MongoDB group is 1,099 of its 1,000 lines after the release
    size pass (decision 312).
- Round 3 of release loop v2 (decision 318), concerns with no work yet:
  - `remove --subject` deletes the sink objects and the kept check of the
    sink, but a kept check already in the working tree still runs
    (trial 45).
  - Captures keep raw numeric identifiers such as `customer:3223` in
    Redis keys (trial 45).
  - `init --yes` on a Node.js app does not edit the JavaScript, while the
    README shows the edits (trial 47).
  - Record mode halved write throughput at 16 to 20 concurrent clients
    in the Node.js trials (45, 47).
- Round 2 of release loop v2 (decision 316), concerns with no work yet:
  - `remove --subject` finds no capture for an email that is only in a
    query parameter (trial 43) or only in a dynamic URL path (trial 44).
    Two trials raised it, and it is a privacy concern for deletion on
    request.
  - `/health` stays `capturing: true` while the sink is down and captures
    wait in the spool, so it shows no delivery backlog (trials 42, 44).
  - `init` with an `s3://` sink checks AWS first. A MinIO team must add
    `endpoint` by hand, and the README does not make it obvious (trials
    42, 44).
  - Record mode lowered write throughput by 35% to 38% at 12 to 16
    concurrent clients in the Node.js trials (42, 44). The Axum trial saw
    no latency change at concurrency 8 (43).
  - A seeded MongoDB fix needed an answer in both planted bugs (trial 44).
- Round 1 of release loop v2 (decision 312), concerns with no work yet:
  - `reproit init` compiles a new temporary Rust project from nothing on
    each run, so a Rust team that runs it again after a fix waits for a
    full cold build each time (trial 39 ran out of time on this).
  - A kept check prints "a masked value could not be compared" and still
    passes, so a green check does not prove every masked response value
    (trial 38).
  - `init --check` prints the lifecycle rule for an S3 sink but does not
    apply it on MinIO (trial 41).
  - When the disk and the sink both fail, captures are dropped and
    `capturing` turns false. This is the designed behavior, reported as a
    concern (trial 41).
  - Express with MongoDB at 20 workers: record mode had 38% lower
    throughput and 57% higher p95 (trial 41). The Node.js CPU gate covers
    CPU per request, not throughput at saturation.
- Open limits of decision 327, crash captures that a kill can still lose:
  - The Node.js SDK encodes a capture after the response, so a kill in the
    few milliseconds between the two loses it.
  - A capture that waits for overlapping operations (`CAPTURE_WAIT`, at
    most 5 s) is only in memory until the wait ends.
- `examples/crash.sh` on a Linux host with SELinux: the bind mounts need
  `:z`.
- The Postgres and MySQL seeded containers still use `--rm` and read the
  published port at once, so a server that ends at start gives an unclear
  error, as MongoDB did before decision 228.
- The `seed mongodb` adapter is at 1,000 of 1,000 lines (decision 349).
- Node.js record cost: the CPU gate passes at 135 to 145 us against 150 us
  (decisions 209 and 225), a small margin. The `pending` records of the work
  at `a13b9ab` give 152 to 170 us, so the gate fails (decision 243). The
  next steps are the fetch hook (about 37 us for two calls, most of it
  `Headers` iteration and the rebuilt Response) and the Postgres and Redis
  hooks (about 18 us each).
- The forced parse of each crypto journal record (about 9.6 us per request).
- Replay across platforms for SigV4-signed calls.
- The TypeScript gaps in the order of "Market order": Express 4, the
  default Prisma client, NestJS on Express and on Fastify, Mongoose, axios,
  and Hono. Then test `node-fetch` and `got` through the hooked `http`
  module, and list them as hooked.
- The hosted storage contract in this file, and the `reproit login` client
  (decision 346).
- .NET and Spring SDKs, after Python (decision 345).
- Run `.github/workflows/compat.yml` on GitHub.
- A field rule value of 4 or more characters is also replaced inside other
  words (`Will` in `Willow`).
- A card sub-run after an escaped tab in plain text is missed by `find`.
- A card and a value that holds its digits in one capture: the scrub
  masks the found card in all its places, so `4111111111111111.5` becomes
  a mask and `.5` when `4111111111111111` is also in the capture.
- A new environment variable read at startup makes every kept check
  `diverged` until each one is answered.
- The `keep` review list can run to hundreds of lines (`NODE_V8_COVERAGE`
  reads, a whole Redis `INFO` reply).
- A field rule hides the clue in `reproit <id>` differences, and hosts from the
  environment show as masks.
- `remove --reason` on a kept check also deletes the raw capture, and
  `--help` does not say so.
- `sink::load` ID validation, the GCS token scope, and `init --sink` that
  sets no endpoint.
- A MongoDB crash or OOM capture inside a transaction is not keepable
  (trial 58): seeded replay runs past the cut into an unrecorded
  `abortTransaction` and then a `Math.random` read, so it gives `diverged`.
  Decision 333 covers a held write outside a transaction.
- A changed MongoDB filter (`$regex` to an exact match) cannot seed the empty
  result that the fixed query needs, and `keep --answer` refuses an answer
  that does not match the filter (trial 58). Decision 319 covers MySQL and
  Postgres only.
- An OOM crash capture of the Axum app replays to the kill before its
  outbound HTTP call and stays `still_fails`, so no fixed OOM check was kept
  (trial 57). Not yet shown to be a defect.
- `/health` `capturing` stays true when a full journal cannot spool and an
  upload fails, so the capture is lost with no signal (trial 59).
- `init --check` does not name global `fetch` (undici) as hooked, and the
  README list of Node.js libraries does not name it (trial 59).
- The `todo-axum` p99 gate on strix after decision 337: it gave +11.74%
  before the fix while strix was busy with other work. Run it again on a
  quiet strix.
- The p99 gate needs the edge proxy of `examples/services/dev`. On a Linux
  host with SELinux, Traefik needs `label=disable`, and the bench creates
  the captures bucket before Traefik routes MinIO (decision 336).
- Decision 433, open:
  - The lock-timeout check of trial 69 diverges at a clock read in the
    target. Fastify reads `performance.now()` when the response finishes.
    The raw captures of trial 69 hold no monotonic read in any Fastify
    operation (`GET /health` holds one wall read), but replay makes those
    reads in the operation. A recording of the same app shape on the DGX
    holds them (Node.js 22.23.5: monotonic, wall, wall, monotonic), also
    for requests on one keep-alive connection. The cause in the trial's
    environment (a container on strix under load) is not found.
    Node.js 24 records fewer of these reads (monotonic, wall), so the
    recorded set also depends on the Node.js version.
  - Seeded replay in a CI job that runs in a container with the Docker
    socket of its host cannot reach the socket folder, which the daemon
    makes in its own file system. Mounting the temporary folder at the
    same path works. The CLI could pick the `Exec` route of decision 340
    when the daemon does not see its folder.
