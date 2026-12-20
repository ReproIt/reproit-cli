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
| `crates/capsule` | Redaction, sealing (XChaCha20-Poly1305), and Cloud metadata |
| `crates/engine` | Control server, capture assembly, tail buffer, matcher, sinks, notices |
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

HTTP opens a new upstream connection per request, so most of its overhead is TCP connect.

### Real app under load

PawSome-Backend (FastAPI, one uvicorn worker, Postgres 17.12, Redis 7.4.9) on an NVIDIA GB10 Linux host, `GET /matches/super-woof/remaining` (one Postgres `SELECT` and one Redis `GET` per request). `oha`, 15 s warmup, 3 interleaved 30 s runs per setting, medians. The baseline runs the same app with the SDK and no proxy. The proxy runs use the default `reproit init` config, so no passing request is recorded. All runs had 0 errors.

| Concurrency | Throughput (req/s) | p50 (ms) | p95 (ms) | p99 (ms) | Proxy CPU, RSS |
|---|---:|---:|---:|---:|---|
| 16, baseline | 1,538 | 9.6 | 13.4 | 45.6 | |
| 16, proxy | 1,127 (-26.7%) | 13.4 (+3.7) | 16.2 (+2.8) | 59.3 (+13.8) | 41% of a core, 13.8 MiB |
| 64, baseline | 1,396 | 42.5 | 110.1 | 151.2 | |
| 64, proxy | 1,047 (-25.0%) | 15.9 (-26.6) | 220.2 (+110.1) | 332.4 (+181.2) | 40% of a core, 13.9 MiB |

The app worker is the bottleneck in every run. The proxy process uses less than half a core. Most of the cost is the per-request work of the SDK in the app: the control round trip per request and the `REPROIT.OP` tag before each Redis command. A handler that does more work per request has a smaller percentage. At 64 connections the latency distribution has a different shape: p50 goes down, but p95 and p99 double. In a 600 s run at 64 connections, proxy RSS grew from 13.4 to 14.7 MiB and then stayed flat.

## Limits

- **Upstream TLS:** system roots, or `[proxy] upstream_ca = "path/to/ca.pem"`. No client certificates.
- **Connections:** HTTP records up to 512 concurrent connections, then relays up to 4,096 more unrecorded. Idle connections close after `[proxy] idle_timeout_secs` (default 300).
- **Postgres:** pipelined `Parse`/`Flush` (asyncpg) works. `Flush` after `Bind`/`Execute` (`pg-cursor`) is not replayed.
- **MySQL:** `COM_QUERY` and prepared statements only. `LOAD DATA LOCAL`, cursors, `COM_CHANGE_USER`, and long data relay unrecorded. TLS with `caching_sha2_password` needs server-cached fast auth.
- **MongoDB:** one host per URL (no `mongodb+srv://`). No compression, exhaust cursors, or X.509/AWS auth in replay.
- **Jobs:** replay waits up to `[app] request_timeout_ms` for `runOp`. A Rust job panic records only if the process exits.
