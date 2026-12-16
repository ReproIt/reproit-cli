# Development, Benchmarks, and Detailed Limits

## Build from source

```sh
cargo build --release -p reproit-cli
# binary: target/release/reproit
```

Install a shim from a local checkout at `../reproit-cli`, next to your app:

```sh
(cd ../reproit-cli/sdk/node && npm ci && npm run build)   # once: builds dist/
npm install ../reproit-cli/sdk/node
uv add --editable ../reproit-cli/sdk/python
cargo add reproit --path ../reproit-cli/sdk/rust
dotnet add reference ../reproit-cli/sdk/dotnet/Reproit/Reproit.csproj
dotnet add reference ../reproit-cli/sdk/dotnet/Reproit.EfCore/Reproit.EfCore.csproj   # EF Core only
```

On macOS and Linux, `dotnet-install` puts `dotnet` in `~/.dotnet/dotnet`. Add `~/.dotnet` to `PATH` if needed.

## Repository layout

| Path | Contents |
|---|---|
| `crates/record` | Capture schema, call keys, answers, control messages, validation |
| `crates/proxy` | Postgres v3, Redis RESP2/3, MySQL, MongoDB `OP_MSG`, HTTP/1.1 and CONNECT proxies |
| `crates/engine` | Control server, capture assembly, tail ring buffer, matcher, redaction, sealing, local/S3/Cloud sinks |
| `crates/cli` | The `reproit` binary and MCP server |
| `sdk/{node,python,rust,dotnet}` | Pure-language MIT shims with unit tests and live E2E golden tests |
| `examples/{node,python,rust,dotnet}` | Minimal starter apps showing SDK wiring |
| `examples/multi-service` | Two-service (Node.js + Python) trace example and CI golden test |
| `scripts/` | `ci.sh`, `e2e-services.sh`, `latency.py`, `loc.sh` |
| `docs/` | Protocol spec, guides, security, benchmarks, real-world validation |

## Checks (`./scripts/ci.sh`)

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings   # unsafe_code forbid, all + pedantic deny
cargo test --workspace
(cd sdk/node && npm ci && npm test)
(cd sdk/python && uv run ruff check . && uv run ruff format --check . && uv run mypy --strict && uv run pytest -q)
(cd sdk/dotnet && dotnet format Reproit.sln --verify-no-changes && dotnet build Reproit.sln -warnaserror && dotnet test Reproit.Tests)
examples/multi-service/demo.sh
scripts/loc.sh --check
```

Each SDK golden test records a failing request against real Postgres, Redis, and HTTP servers, then stops them all.
It checks `still_fails` (`upstream_sockets: 0`) -> `fixed` -> `keep` -> `check PASS` -> revert -> `REGRESSION`.
The Rust workspace suite adds live MySQL 8.4, MongoDB 8.0.4, upstream TLS, and `SIGKILL` crash tests.

## Size

`scripts/loc.sh --check` counts physical lines of `.rs`, `.ts`, `.py`, and `.cs`. It skips examples, fixtures, build output, and dependencies.
It fails on the totals below or on any file over 500 lines.

| Component | Production | Tests | Total |
|---|---:|---:|---:|
| crates/record | 1490 | 461 | 1951 |
| crates/proxy | 4826 | 2643 | 7469 |
| crates/engine | 3296 | 2132 | 5428 |
| crates/cli | 4737 | 1593 | 6330 |
| sdk/node | 1059 | 1032 | 2091 |
| sdk/python | 963 | 979 | 1942 |
| sdk/rust | 758 | 980 | 1738 |
| sdk/dotnet | 772 | 828 | 1600 |
| scripts | 212 | 0 | 212 |
| **Total** | **18113** | **10648** | **28761** |

## Record-mode overhead

Measured with `uv run scripts/latency.py --calls 2000`: microseconds over loopback, 2,000 calls per protocol after 100 warmup calls, direct and proxied in turn.

Quiet Linux host (AMD Ryzen AI Max+ 395, `postgres:17` container, Postgres 17.12, Redis 8.0.2, 16 CPUs):

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Direct p99 | Proxied p99 | Overhead p99 |
|---|---:|---:|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 61 | 73 | +12 | 130 | 194 | +64 |
| Redis (`GET`) | 46 | 52 | +6 | 136 | 175 | +39 |
| HTTP (`GET`, 13-byte body) | 143 | 273 | +130 | 278 | 480 | +202 |

Busy M1 Ultra Mac (host load ~9):

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Direct p99 | Proxied p99 | Overhead p99 |
|---|---:|---:|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 57 | 88 | +31 | 152 | 200 | +48 |
| Redis (`GET`) | 149 | 174 | +26 | 300 | 351 | +50 |
| HTTP (`GET`, 13-byte body) | 108 | 282 | +174 | 234 | 526 | +291 |

The HTTP proxy opens a new upstream connection per request, so most HTTP overhead is TCP connect.
This script does not measure MySQL or MongoDB.

## Detailed limits

These add to the [README limits](../README.md#limits).

- **Upstream TLS:** system roots for Postgres (`sslmode=require`), Redis (`rediss://`), MySQL (`ssl-mode=REQUIRED`), MongoDB (`tls=true`), and HTTPS. For a private CA, set `[proxy] upstream_ca = "path/to/ca.pem"`. No client certs.
- **Connection and idle caps:** the HTTP proxy records up to 512 concurrent connections. Past that, it fails open (unbuffered relay) for up to 4,096 more, with a throttled warning. It closes connections idle for `[proxy] idle_timeout_secs` (default 300 s).
- **Postgres:** pipelined `Parse`/`Flush` before `Sync` (`asyncpg`) works. Replay does not serve `Flush` after `Bind`/`Execute` (`pg-cursor`). Lazy setup queries on the first request, outside known connection-bootstrap statements, belong to that first request.
- **MySQL:** `COM_QUERY` and prepared statements are recorded. `LOAD DATA LOCAL`, cursors, `COM_CHANGE_USER`, and long data relay unrecorded. Upstream TLS with `caching_sha2_password` needs server-cached fast auth.
- **MongoDB:** one host per URL (`directConnection=true`, no `mongodb+srv://`). No compression or exhaust cursors. No X.509 or AWS auth in replay.
- **Redaction:** binary wire payloads stay intact (encrypted, never changed in length). Secrets shorter than 8 characters are replaced only at their source field. Lookups by a derived hash of a redacted token diverge on replay.
- **Jobs and `captureNow`:** `runOp` replay waits up to `[app] request_timeout_ms` for the app to reach the matching op. A Rust job panic records only if the process exits (`process_crashed`). `captureNow` writes when the op ends.
- **Excluded by design:** seeded DB replay, on-disk crash journals, SQL-AST redaction, card-number detection, source rewriting, lockfile scanning, and native SDK bindings.
