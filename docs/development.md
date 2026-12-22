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
| `crates/proxy` | Postgres, Redis, MySQL, SQL Server, MongoDB, NATS, AMQP 0-9-1, Kafka, HTTP/1.1, HTTP/2 (gRPC), and CONNECT proxies |
| `crates/capsule` | Redaction, sealing (XChaCha20-Poly1305), and Cloud metadata |
| `crates/engine` | Control server, capture assembly, tail buffer, matcher, sinks, notices |
| `crates/cli` | The `reproit` binary and MCP server |
| `sdk/` | Node.js, Python, Rust, .NET SDKs with unit and live end-to-end tests |
| `examples/` | Starter apps and the multi-service golden test |

## Checks

`./scripts/ci.sh` runs `cargo fmt --check`, `clippy -D warnings` (pedantic, no `unsafe`), `cargo test --workspace`, each SDK's lint and tests, `examples/multi-service/demo.sh`, and `scripts/loc.sh --check` (line limits, max 500 lines per file).

Each SDK golden test records a failure against real Postgres, Redis, and HTTP, stops them, and checks `still_fails` (`upstream_sockets: 0`), `fixed`, `keep`, `check PASS`, revert, `REGRESSION`. The Rust suite adds MySQL 8.4, MongoDB 8.0.4, upstream TLS, and `SIGKILL` crash tests. `sdk/node/test/brokers.test.ts` runs the same flow against NATS 2 (JetStream), RabbitMQ 4, and Redpanda in Docker with `@nats-io/transport-node`, `amqplib`, and `kafkajs`, and ends with a kept success check that reports the removed publish as a missing write (`REGRESSION`).

## SQL Server live test

`crates/proxy/tests/mssql_live.rs` starts `mcr.microsoft.com/mssql/server:2022-latest` as `reproit-mssql-live-<pid>` (`--rm`), records through the proxy with a `tiberius` client, replays with no server, and records again with upstream TLS. It skips with a message when Docker is missing or the image cannot be pulled. The image is x86_64 only, so the test also skips on other CPUs. Set `REPROIT_MSSQL_LIVE=1` to run it under emulation.

```sh
cargo test -p reproit-proxy --test mssql_live -- --nocapture
```

The first run pulls about 1.5 GB, and the server needs about 20 seconds to start. The fake-server tests (`mssql_flow`, `codec_mssql`) need no Docker.

## Record overhead

`uv run scripts/latency.py --calls 2000`: microseconds over loopback, 100 warmup calls. Quiet Linux host (Ryzen AI Max+ 395, Postgres 17.12, Redis 8.0.2):

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Overhead p99 |
|---|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 61 | 73 | +12 | +64 |
| Redis (`GET`) | 46 | 52 | +6 | +39 |
| HTTP (`GET`, 13-byte body) | 143 | 273 | +130 | +202 |

HTTP opens a new upstream connection per request, so most of its overhead is TCP connect.

### Real app under load

PawSome-Backend (FastAPI, one uvicorn worker, Postgres 17.12, Redis 7.4.9) on an NVIDIA GB10 Linux host, `GET /matches/super-woof/remaining` (one Postgres `SELECT` and one Redis `GET` per request). `oha`, 15 s warmup, 3 interleaved 30 s runs per setting, medians. The baseline runs the same app with the SDK and no proxy. The proxy runs use the default `reproit init` config, so no passing request is recorded. All runs had 0 errors. Before is `reproit` and the Python SDK 0.2.0. After is the Python SDK that sends the ASGI `start` and `end` frames on an asyncio connection. The two runs were back to back on the same host.

| Concurrency | Throughput (req/s) | p50 (ms) | p95 (ms) | p99 (ms) | Proxy CPU, RSS |
|---|---:|---:|---:|---:|---|
| 16, baseline | 1,520 | 9.8 | 13.6 | 46.1 | |
| 16, proxy, before | 1,063 (-26.9%) | 14.0 | 17.4 | 64.3 | 26% of a core, 13.7 MiB |
| 16, proxy, after | 1,224 (-19.4%) | 12.0 (+2.2) | 16.4 (+2.8) | 58.9 (+12.9) | 40% of a core, 13.6 MiB |
| 64, baseline | 1,384 | 42.8 | 111.0 | 153.4 | |
| 64, proxy, before | 1,002 (-27.3%) | 15.1 | 276.4 | 490.2 | 24% of a core, 13.5 MiB |
| 64, proxy, after | 1,149 (-17.0%) | 14.1 (-28.7) | 191.8 (+80.8) | 308.1 (+154.8) | 39% of a core, 13.6 MiB |

The before percentages use the baseline of their own run (1,455 and 1,378 req/s). The app worker is the bottleneck in every run. The proxy process uses less than half a core. Before the fix, the middleware waited for each `start` reply through a reader thread, so each request paid a thread wakeup and a GIL handoff. The remaining cost is per-request SDK work in the app: about 50 us in the middleware, about 40 us in the asyncpg SQL tag, and about 18 us in the `REPROIT.OP` tag before each Redis command (ablations on the same host). A handler that does more work per request has a smaller percentage. At 64 connections p50 goes down, but p95 and p99 rise. In a 600 s run at 64 connections (0.2.0), proxy RSS grew from 13.4 to 14.7 MiB and then stayed flat.

## Limits

- **Upstream TLS:** Mozilla and system roots, or `[proxy] upstream_ca = "path/to/ca.pem"`. No client certificates.
- **Connections:** HTTP records up to 512 concurrent connections, then relays up to 4,096 more unrecorded. Idle connections close after `[proxy] idle_timeout_secs` (default 300).
- **HTTP/2 and gRPC:** h2c with prior knowledge and TLS ALPN `h2`, up to 128 open streams per connection. A stream over 4 MiB, and a stream whose response starts before its request ends (bidirectional gRPC), pass on unrecorded. A bad first frame relays the connection raw. Trace hops and h2c by `Upgrade` stay HTTP/1.1, and an `--answer` file cannot set trailers. Python `grpcio` computes a deadline from `time.time()`, which replay gives as recorded, so a call with `timeout=` fails with `DEADLINE_EXCEEDED` in replay.
- **Postgres:** pipelined `Parse`/`Flush` (asyncpg) works. `Flush` after `Bind`/`Execute` (`pg-cursor`) is not replayed.
- **MySQL:** `COM_QUERY` and prepared statements only. `LOAD DATA LOCAL`, cursors, `COM_CHANGE_USER`, and long data relay unrecorded. TLS with `caching_sha2_password` needs server-cached fast auth.
- **SQL Server:** TDS 7.4 over TCP with SQL logins. `SQLBatch`, RPC `sp_executesql` and named procedures, `TransactionManager` requests, and `Attention` are recorded. Prepared RPCs (`sp_prepare`, `sp_execute`, `sp_prepexec`), batched RPCs, table-valued parameters, and `text`, `ntext`, `image`, `sql_variant`, and CLR types in a parameter close replay. Record relays them unrecorded. Bulk copy, MARS, Windows or Entra authentication (`SSPI`, `FedAuth`), and `Encrypt=Strict` fail open in record and close the connection in replay. A named instance is refused. The app talks plain TDS to the proxy (`Encrypt=False` is forced in its URL). When the URL has `Encrypt=True`, the proxy sends `ENCRYPT_ON` upstream and wraps TLS in `PRELOGIN` packets as the protocol requires, and `TrustServerCertificate=True` accepts any server certificate. Without `Encrypt` the upstream link is plain, because `ENCRYPT_OFF` still encrypts the login and a proxy cannot pass it through. The login user and password are never stored: the capture holds only the server's reply. A reply over 4 MiB passes on unrecorded.
- **MongoDB:** one host. `mongodb+srv://` and host lists are pinned to the primary at start, so a failover needs a restart. No `loadBalanced=true`. No compression, exhaust cursors, or X.509/AWS auth in replay.
- **Brokers:** outbound publishes during a request only. The messages a consumer receives are recorded by the job wrapper of the SDK ([sdks.md](sdks.md#background-jobs)), not by the proxy, and a consumer connection fails open. NATS: no TLS (`tls_required` fails open). Kafka: one bootstrap broker, which must lead every partition the app writes, Produce v3 to v8, no compression, no SASL. A publish that the client sends after the request ends is not part of the capture: flush or await the publish in the handler.
- **Jobs:** replay waits up to `[app] request_timeout_ms` for the job. A capture with a `job` field needs this version of `reproit` or later: an older one replays it with an empty payload.
