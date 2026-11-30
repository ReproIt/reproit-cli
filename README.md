# Repro It

Repro It saves failures and successes to make software more robust. When a web
server has a bug, a developer or an agent replays it on their own machine,
fixes it, and proves the fix with real traffic. Replay needs no database,
network, or secrets.

## How it works

1. The SDK in your server records each request with every input from outside
   the process: database rows, HTTP responses, cache replies, the clock,
   randomness, and secret crypto results. A failure, and a sample of
   successes, becomes a redacted capture in your S3 bucket or in
   `.reproit/`.
2. `reproit check` replays a capture against your current code in a sandbox
   with no network. It tells you `still_fails`, `fixed`, `same`, `changed`,
   `diverged`, or `stale`.
3. `reproit keep` makes a capture a check in `reproit/kept/`. Commit it, and
   CI replays it on every change.

## Use

Rust (Axum):

```rust
reproit::init!();
let pool = reproit::sqlx::PgPool::connect(&reproit::env::var("DATABASE_URL")?).await?;
let app = Router::new().route("/todos", get(list)).layer(reproit::Layer::new());
reproit::serve(("0.0.0.0", 8080), app).await?;
```

TypeScript (Express or Fastify):

```ts
import "@reproit/sdk/register";
import * as reproit from "@reproit/sdk";

app.use(reproit.express());
```

Then:

```sh
reproit init            # reproit.toml, and clippy.toml for Rust
reproit list            # captures in the sink
reproit check <id>      # replay and compare
reproit debug <id>      # replay under a debugger
reproit keep <id>       # keep it as a check
```

## Layout

| Directory | Contents |
|---|---|
| `crates/record` | What a capture is: types, canonical encoding, limits, `reproit.toml` |
| `crates/engine` | Capture buffer, redaction, sampling, sink, replay socket, matching, compare, minimize |
| `crates/cli` | The `reproit` command and the replay sandboxes |
| `crates/sdk` | The Rust SDK |
| `sdk-ts` | The TypeScript SDK and its N-API binding to the engine |
| `examples` | The reference scenario in Axum and Express: the acceptance tests |
| `docs/design.md` | The design and the decisions log |

## Check

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd sdk-ts && npm ci && npm run build:native && npm run typecheck && npm run lint && npm test)
examples/acceptance.sh todo-axum      # needs Docker
examples/acceptance.sh todo-express
examples/bench.sh todo-axum           # record-mode overhead
```
