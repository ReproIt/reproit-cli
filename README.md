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

Node.js 22.18 or later. The package carries the engine and the `reproit`
command, prebuilt for Linux (x64 and arm64, glibc and musl), macOS (x64 and
arm64), and Windows (x64), so no Rust toolchain is needed. Until the first
release is on npm, install the packed file:

```sh
npm install ./reproit-sdk-0.1.0.tgz
npx reproit init
```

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
`package.json` or `Cargo.toml`. For Node.js it adds the register import to
your entry file. For Rust it writes `clippy.toml` and a `build.rs`.

## Node.js (Express or Fastify)

The SDK is an ES module (`"type": "module"` in your `package.json`). Import
it first in your entry file, then add the middleware. Recording is the
default mode once the SDK loads. `REPROIT_MODE=off` turns it off.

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

## Rust (Axum)

Every call that leaves the process goes through a `reproit` wrapper.
`reproit init` writes a `clippy.toml` that bans the raw calls, so
`cargo clippy` shows each one you missed.

```rust
use reproit::{redis, sqlx};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    reproit::init!();
    tracing_subscriber::registry().with(reproit::log::Layer).init();
    let db = sqlx::PgPool::connect(&reproit::env::var("DATABASE_URL")?).await?;
    let cache = redis::Client::open(&reproit::env::var("REDIS_URL")?)?.connection().await?;
    let http = reproit::http::Client::default();
    let app = Router::new()
        .route("/items", get(list))
        .with_state(AppState { db, cache, http })
        .layer(reproit::Layer::new());
    reproit::serve("0.0.0.0:8080", app).await?;
    Ok(())
}

async fn list(State(state): State<AppState>) -> Result<Json<Vec<Item>>, AppError> {
    let items = sqlx::query("SELECT id, name, stock FROM items WHERE stock > $1")
        .bind(0_i64)
        .fetch_all::<Item>(&state.db)
        .await?;
    Ok(Json(items))
}
```

| Instead of | Use |
|---|---|
| `sqlx::PgPool`, `sqlx::query` | `reproit::sqlx::PgPool`, `reproit::sqlx::query(..).bind(..).fetch_all::<T>(&pool)` (rows decode with `serde`) |
| `redis::Client` | `reproit::redis::Client`, `reproit::redis::cmd("GET").arg(key).query::<T>(&mut conn)` |
| `reqwest::Client` | `reproit::http::Client` |
| `std::env::var` | `reproit::env::var` |
| `SystemTime::now`, `Instant::now`, `chrono::Utc::now` | `reproit::time::now`, `reproit::time::Instant::now`, `reproit::time::utc` |
| `tokio::time::sleep`, `interval`, `timeout` | `reproit::time::sleep`, `interval`, `timeout` |
| `rand`, `Uuid::new_v4` | `reproit::rand::u64`, `reproit::rand::fill`, `reproit::uuid::new_v4` |
| `tokio::spawn` | `reproit::spawn` |
| `jsonwebtoken`, `argon2` | `reproit::crypto::jwt_encode`, `jwt_decode`, `argon2_hash`, `argon2_verify` |
| `axum::serve` | `reproit::serve` |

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
  every 30 seconds, and `want` waits up to 2 minutes.

Each error (its type, place, and route) gives at most one capture per
minute.

## Configure

`reproit init` writes `reproit.toml`:

```toml
[app]
start = "node server.js"   # from package.json scripts.start or main

[sink]                      # where captures go. Without it: .reproit/captures/
kind = "s3"                 # s3, gcs, azure, or dir
url = "s3://acme-captures/api"

[redact]
fields = ["$.email", "$.password"]
```

Each sink uses the standard credentials of its platform (the AWS chain, Google
Application Default Credentials, an Azure SAS token, key, or managed
identity). Credential headers, environment values, and the `[redact]` fields
are masked before anything is written to disk or sent.

To keep crashes that kill the process, start the app with the supervisor:

```dockerfile
CMD ["reproit", "run", "--", "node", "server.js"]
```

## Fix a bug

```sh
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

`diverged` means the replay met a call it cannot answer, so it proves
nothing. It does not fail `check` by default. Add it to `[check] block` in
`reproit.toml` to make CI fail on it.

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
```
