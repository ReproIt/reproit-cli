# Development

## Build from source

```sh
cargo build --release -p reproit-cli   # binary: target/release/reproit
```

Install an SDK from a checkout at `../reproit-cli`, next to your app:

```sh
(cd ../reproit-cli/sdk/node && npm ci && npm run build)   # once: builds dist/
npm install ../reproit-cli/sdk/node
uv add --editable ../reproit-cli/sdk/python
cargo add reproit --path ../reproit-cli/sdk/rust
dotnet add reference ../reproit-cli/sdk/dotnet/Reproit/Reproit.csproj
dotnet add reference ../reproit-cli/sdk/dotnet/Reproit.EfCore/Reproit.EfCore.csproj   # EF Core only
```

## Layout

| Path | Contents |
|---|---|
| `crates/record` | Capture schema, call keys, answers, control messages |
| `crates/proxy` | Postgres, Redis, MySQL, MongoDB, HTTP/1.1 and CONNECT proxies |
| `crates/engine` | Control server, capture assembly, tail buffer, matcher, redaction, sealing, sinks |
| `crates/cli` | The `reproit` binary and MCP server |
| `sdk/` | Node.js, Python, Rust, .NET SDKs with unit and live end-to-end tests |
| `examples/` | Starter apps and the multi-service golden test |

## Checks

`./scripts/ci.sh` runs `cargo fmt --check`, `clippy -D warnings` (pedantic, no `unsafe`), `cargo test --workspace`, each SDK's lint and tests, `examples/multi-service/demo.sh`, and `scripts/loc.sh --check` (line limits, max 500 lines per file).

Each SDK golden test records a failure against real Postgres, Redis, and HTTP, stops them, and checks `still_fails` (`upstream_sockets: 0`), `fixed`, `keep`, `check PASS`, revert, `REGRESSION`. The Rust suite adds MySQL 8.4, MongoDB 8.0.4, upstream TLS, and `SIGKILL` crash tests.

## Record overhead

`uv run scripts/latency.py --calls 2000`: microseconds over loopback, 100 warmup calls. Quiet Linux host (Ryzen AI Max+ 395, Postgres 17.12, Redis 8.0.2):

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Overhead p99 |
|---|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 61 | 73 | +12 | +64 |
| Redis (`GET`) | 46 | 52 | +6 | +39 |
| HTTP (`GET`, 13-byte body) | 143 | 273 | +130 | +202 |

HTTP opens a new upstream connection per request, so most of its overhead is TCP connect. MySQL and MongoDB are not measured. A busy M1 Ultra Mac (load about 9) gave p50 overheads of +31 (Postgres), +26 (Redis), and +174 (HTTP).

## Limits

- **Upstream TLS:** system roots, or `[proxy] upstream_ca = "path/to/ca.pem"`. No client certificates.
- **Connections:** HTTP records up to 512 concurrent connections, then relays up to 4,096 more unrecorded. Idle connections close after `[proxy] idle_timeout_secs` (default 300).
- **Postgres:** pipelined `Parse`/`Flush` (asyncpg) works. `Flush` after `Bind`/`Execute` (`pg-cursor`) is not replayed. Lazy pool setup queries belong to the first request.
- **MySQL:** `COM_QUERY` and prepared statements only. `LOAD DATA LOCAL`, cursors, `COM_CHANGE_USER`, and long data relay unrecorded. TLS with `caching_sha2_password` needs server-cached fast auth.
- **MongoDB:** one host per URL (no `mongodb+srv://`). No compression, exhaust cursors, or X.509/AWS auth in replay.
- **Jobs:** replay waits up to `[app] request_timeout_ms` for `runOp`. A Rust job panic records only if the process exits.
- **Not built, by design:** seeded DB replay, crash journals, SQL-AST redaction, card-number detection, source rewriting, native bindings.
