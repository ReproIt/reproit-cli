# Repro It

Repro It turns a production failure into an offline sandbox of that exact failure.
Test your fix with no database, Redis, or network, then keep it as a CI check.

- One Rust wire-proxy binary (`reproit`) plus thin, pure-language MIT shims for Node.js, Python, Rust, and .NET.
- Records Postgres, MySQL, MongoDB, Redis, and outbound HTTP/HTTPS, plus clock, random, UUID, env, and auth-claim reads.
- Captures are redacted and encrypted (`XChaCha20-Poly1305`) before they leave the machine. Every proxy or shim fault fails open.

## Install

CLI for macOS (Apple Silicon) and Linux (x86_64, arm64). Other platforms: [build from source](docs/development.md#build-from-source).

```sh
curl -fsSL https://github.com/ReproIt/reproit-cli/releases/latest/download/install.sh | sh
reproit init -- node server.js
```

`reproit init` creates `.reproit/config.toml`, a local capture key `.reproit/local.key` (git-ignored, use `REPROIT_KEY` in production and CI), and a local HTTPS dev CA ([security.md](docs/security.md)).

Add the shim for your language. Starters are in [examples/](examples). Registry setup is in [releasing.md](docs/releasing.md).

```sh
npm install @reproit/node        # Node.js 24+
uv add reproit                   # Python 3.12+
cargo add reproit                # Rust (Axum / Tower)
dotnet add package Reproit       # .NET 8 (plus Reproit.EfCore for EF Core)
```

## Loop

```sh
reproit proxy -- node server.js              # record failures (and crashes / asserts)
reproit list                                 # inspect captured bugs and success flows
reproit <id>                                 # replay offline (upstream_sockets: 0) -> still_fails, then fixed
reproit keep <id> --name "checkout-null"     # lock into .reproit/checks/
reproit check --markdown                     # run all kept checks in CI
```

## Features

- **Debugger:** `reproit <id> --debug -- node --inspect-brk=9229 server.js` turns off timeouts. Also `debugpy`, `pdb`, `lldb`, `gdb`. See [verification.md](docs/verification.md).
- **New calls after a refactor (`diverged`):** `--answer <call_key> reply.json` supplies the reply, or injects `{"error": "timeout"}`. Save with `reproit keep --update`. See [answers.md](docs/answers.md).
- **Multi-service traces:** `reproit trace <trace_id>` replays services against each other, with DBs, caches, and third-party APIs offline. Tail capture adds `200 OK` hops. See [traces.md](docs/traces.md).
- **Behavioral diffs:** sampled `2xx` traffic (`sample_success_cooldown_secs`) or authored checks (`reproit create --success`) catch silent JSON and write regressions in CI. `reproit check --value opt_enabled=false` tests a flag flip offline. See [verification.md](docs/verification.md).
- **Coding agents:** `claude mcp add reproit -- reproit mcp` plus [skill/reproit/SKILL.md](skill/reproit/SKILL.md) let Claude Code or Codex reproduce, fix, and keep bugs.
- **Cloud:** `reproit init --cloud` syncs encrypted capsules to Repro It Cloud, with Slack, Linear, and Jira tickets. See [cloud-and-notifications.md](docs/cloud-and-notifications.md).

## Attribution

When concurrent requests share DB or Redis pools, tag each call with its op ID. Otherwise the overlapping ops are dropped as `dropped_ambiguous`.

Node.js: `instrumentPg(pg)`, `instrumentRedis(Redis)` or `instrumentRedis(redis)`. Python: `PgConnection`, `PgAsyncConnection` (psycopg 3), `AsyncpgConnection` (asyncpg), `reproit.instrument_redis()`.
.NET and Rust: `ReproitCommandInterceptor` (EF Core) or `tagSql` / `tag_sql`. Full setup, MySQL, MongoDB, and driver notes: [sdks.md](docs/sdks.md#attribution).

## Limits

- Replays one request (or `runOp` job) with its captured I/O and `recordValue` hooks in a fresh process. It does not reproduce uncaptured multi-request heap corruption, thread data races, or infrastructure failures (BGP, DNS, kernel, cluster failover).
- Relayed without recording: Postgres `COPY`, Redis pub/sub and push frames, HTTP/2, WebSocket, and messages or packets over 4 MiB.
- TLS, per-protocol, driver, and redaction limits: [development.md](docs/development.md#detailed-limits).

## Docs

- [sdks.md](docs/sdks.md): shim setup, attribution, `verifyAuth`, `recordValue`, `assert`, `runOp`
- [traces.md](docs/traces.md): `reproit trace`, `.reproit/system.toml`, tail capture
- [verification.md](docs/verification.md): `--debug`, `reproit create`, success checks, `--value`, CI, MCP
- [cloud-and-notifications.md](docs/cloud-and-notifications.md): Cloud, Slack/Linear/Jira, dedup, store quota
- [answers.md](docs/answers.md): `--answer` reply shapes, typed Postgres columns, faults
- [security.md](docs/security.md): capture key, rotation, the local HTTPS CA
- [protocol.md](docs/protocol.md): wire, control-socket, and capture contract
- [development.md](docs/development.md): build, layout, checks, LOC limits, benchmarks, detailed limits
- [real-world-validation.md](docs/real-world-validation.md): offline fix of a real FastAPI bug
- [demo.md](docs/demo.md): multi-service trace walkthrough
- [releasing.md](docs/releasing.md): CLI releases and SDK publishing

## License

`reproit` and `crates/`: Elastic License 2.0 (`Elastic-2.0`, [LICENSE](LICENSE)).
The four shims in `sdk/`: MIT (`sdk/*/LICENSE`).
