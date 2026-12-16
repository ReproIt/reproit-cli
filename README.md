# Repro It

When something breaks in production, Repro It gives you an instant sandbox of the exact failure. Test your fix offline — zero database, zero Redis, zero network — and keep it as a CI check so it doesn't happen again.

Repro It is one Rust wire-proxy binary (`reproit`) paired with thin, pure-language MIT shims for **Node.js, Python, Rust, and .NET**. It records Postgres, MySQL, MongoDB, Redis, and outbound HTTP/HTTPS traffic along with deterministic clock, random, UUID, env, and auth-claim reads. Captures are redacted and encrypted (`XChaCha20-Poly1305`) before leaving the machine, and every proxy or shim fault fails open.

## Quickstart

Install the CLI (macOS Apple Silicon, Linux x86_64/arm64; to build from source, see [docs/development.md](docs/development.md#build-from-source)):

```sh
curl -fsSL https://github.com/ReproIt/reproit-cli/releases/latest/download/install.sh | sh
reproit init -- node server.js
```

Add the thin MIT shim for your language (registry setup is in [docs/releasing.md](docs/releasing.md); see [examples/](examples) for working starters):

```sh
npm install @reproit/node        # Node.js 24+
uv add reproit                   # Python 3.12+
cargo add reproit                # Rust (Axum / Tower)
dotnet add package Reproit       # .NET 8 (plus Reproit.EfCore for EF Core)
```

Core loop:

```sh
reproit proxy -- node server.js              # record failures (and crashes / asserts)
reproit list                                 # inspect captured bugs and success flows
reproit <id>                                 # replay offline (upstream_sockets: 0) -> still_fails, then fixed
reproit keep <id> --name "checkout-null"     # lock into .reproit/checks/
reproit check --markdown                     # run all kept checks in CI
```

`reproit init` creates `.reproit/config.toml`, a local capture key `.reproit/local.key` (git-ignored; use `REPROIT_KEY` in production and CI), and a local HTTPS dev CA (see [docs/security.md](docs/security.md)).

## Key workflows

- **Step through in a debugger:** `reproit <id> --debug -- node --inspect-brk=9229 server.js` (also `debugpy`, `pdb`, `lldb`/`gdb`) disables timeouts and attaches your terminal.
- **New queries on refactor (`diverged`):** Pass `--answer <call_key> reply.json` to supply a reply for a call your fix added (or inject `{"error": "timeout"}` to test retry logic); persist with `reproit keep --update`.
- **Multi-service traces:** `reproit trace <trace_id>` replays connected services locally against each other while keeping DBs, caches, and third-party APIs offline — including tail-captured `200 OK` hops ([docs/traces.md](docs/traces.md)).
- **Behavioral diffing & flag flips:** Sample `2xx` traffic (`sample_success_cooldown_secs`) or author checks (`reproit create --success`), catch silent JSON/write regressions in CI, and test feature-flag flips offline with `reproit check --value opt_enabled=false` ([docs/verification.md](docs/verification.md)).
- **Coding agents (MCP):** Run `reproit mcp` (`claude mcp add reproit -- reproit mcp`) and install [skill/reproit/SKILL.md](skill/reproit/SKILL.md) so Claude Code or Codex reproduces, fixes, and locks bugs autonomously.
- **Team sharing & tickets:** `reproit init --cloud` syncs zero-trust encrypted capsules to Repro It Cloud with Slack, Linear, and Jira 2-way ticket closing ([docs/cloud-and-notifications.md](docs/cloud-and-notifications.md)).

## How it works

```text
app + shim --NDJSON over loopback--> reproit control server
app --DATABASE_URL / REDIS_URL / MYSQL_URL / MONGODB_URL / HTTP_PROXY--> reproit proxies
    --> real services (record only; offline replay opens 0 upstream sockets)
```

| Language | Shim | Starter |
|---|---|---|
| Node.js 24+ | `sdk/node` (`@reproit/node`) | [examples/node](examples/node) |
| Python 3.12+ | `sdk/python` (`reproit`) | [examples/python](examples/python) |
| Rust | `sdk/rust` (`reproit`) | [examples/rust](examples/rust) |
| .NET 8 | `sdk/dotnet` (`Reproit`, `Reproit.EfCore`) | [examples/dotnet](examples/dotnet) |
| Multi-service | Node.js + Python trace | [examples/multi-service](examples/multi-service) |

## Attribution

When concurrent requests overlap on shared DB or Redis pools, tag calls with the op ID so captures are never dropped as `dropped_ambiguous`:

- **Node.js:** `instrumentPg(pg)`, `instrumentRedis(Redis)` / `instrumentRedis(redis)`
- **Python:** `PgConnection` / `PgAsyncConnection` (psycopg 3), `AsyncpgConnection` (asyncpg), `reproit.instrument_redis()`
- **.NET / Rust:** `ReproitCommandInterceptor` (EF Core) or `tagSql` / `tag_sql`

See [docs/sdks.md#attribution](docs/sdks.md#attribution) for full setup, MySQL/MongoDB tagging, and driver notes.

## Limits

- **Request & I/O boundaries:** Repro It replays a request (or `runOp` job) and its captured I/O plus any `recordValue` hooks in a fresh process. It does not reproduce uncaptured multi-request heap corruption, thread data races, or infrastructure failures (BGP, DNS, kernel, cluster failover).
- **Relayed without recording:** Postgres `COPY`, Redis pub/sub and push frames, HTTP/2, WebSocket, and messages over 4 MiB.
- **Concurrent untagged traffic:** Untagged overlapping DB/Redis calls mark in-flight ops ambiguous and drop them (counted in `dropped_ambiguous`).
- **Full protocol and driver limits:** See [docs/development.md#detailed-limits](docs/development.md#detailed-limits).

## Documentation

| Guide | Covers |
|---|---|
| [docs/sdks.md](docs/sdks.md) | Node, Python, Rust, and .NET setup, attribution, `verifyAuth`, `recordValue`, `assert`, `runOp` |
| [docs/traces.md](docs/traces.md) | Multi-service `reproit trace`, `.reproit/system.toml`, and tail-triggered `200 OK` capture |
| [docs/verification.md](docs/verification.md) | `--debug`, `reproit create`, `--success`, sampled `2xx` diffing, `--value`, CI, and MCP |
| [docs/cloud-and-notifications.md](docs/cloud-and-notifications.md) | Repro It Cloud, Slack/Linear/Jira notifications, dedup, and store quotas |
| [docs/answers.md](docs/answers.md) | `--answer` reply shapes, typed Postgres columns, and timeout/error fault injection |
| [docs/security.md](docs/security.md) | Capture key handling, rotation, redaction guarantees, and the local HTTPS CA |
| [docs/protocol.md](docs/protocol.md) | Full wire, control-socket, and capture contract |
| [docs/development.md](docs/development.md) | Build from source, repo layout, CI checks, LOC limits, latency benchmarks, detailed limits |
| [docs/real-world-validation.md](docs/real-world-validation.md) | Reproducible offline fix on a real open-source FastAPI bug |
| [docs/demo.md](docs/demo.md) | 3-minute multi-service trace walkthrough (`examples/multi-service`) |
| [docs/releasing.md](docs/releasing.md) | Tagging CLI releases and publishing the four SDK packages |

## License

The `reproit` binary and `crates/` are under the Elastic License 2.0 (`Elastic-2.0`, [LICENSE](LICENSE)). The four shims in `sdk/` are under the MIT license (`sdk/*/LICENSE`).
