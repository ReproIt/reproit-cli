# Development

## Build from source

```sh
cargo build --release -p reproit-cli   # binary: target/release/reproit
```

Install an SDK from a checkout at `../reproit-cli`, next to your app. Build the Node.js SDK once to make `dist/`:

```sh
(cd ../reproit-cli/sdk/node && npm ci && npm run build)
```

Then add the SDK for your language:

```sh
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
| `crates/capsule` | Wire format readers, redaction ([architecture](redaction-architecture.md)), sealing (XChaCha20-Poly1305), and Cloud metadata |
| `crates/engine` | Control server, capture assembly, tail buffer, matcher, sinks, notices |
| `crates/cli` | The `reproit` binary and MCP server |
| `sdk/` | Node.js, Python, Rust, .NET, Go, and Java SDKs with unit and live end-to-end tests |
| `examples/` | Starter apps and the multi-service golden test |

## Checks

```sh
./scripts/ci.sh
```

It stops at the first failure. `./scripts/ci.sh core`, `go`, or `java` runs one part. It needs rustup, Node.js 24 or later with npm, uv, the .NET 8 SDK, Go, Java 17 or later with Maven, Postgres (`initdb`, `pg_ctl`), `redis-server`, and Docker.

On Windows, run:

```sh
powershell -ExecutionPolicy Bypass -File scripts\ci.ps1
```

`ci.sh` runs:

1. `cargo fmt --check`, `clippy -D warnings` (pedantic, no `unsafe`), and `cargo test --workspace`.
2. The edge recorder tests and a `wasm32-unknown-unknown` check.
3. The lint and tests of each SDK.
4. `examples/multi-service/demo.sh`.
5. `scripts/loc.sh --check` (line budgets, max 500 lines per file) and `scripts/check-versions.sh`.

`ci.ps1` builds, lints, and tests the workspace, and checks `install.ps1` against a local release mirror.

### Golden tests

- Each SDK golden test records a failure against real Postgres, Redis, and HTTP, and stops them.
- It then checks `still_fails` (`upstream_sockets: 0`), `fixed`, `keep`, `check PASS`, revert, and `REGRESSION`.
- The Rust suite adds MySQL 8.4, MongoDB 8.0.4, upstream TLS, and `SIGKILL` crash tests.
- `sdk/node/test/brokers.test.ts` runs the same flow against NATS 2 (JetStream), RabbitMQ 4, and Redpanda in Docker, with `@nats-io/transport-node`, `amqplib`, and `kafkajs`.
- The broker test ends with a kept success check that reports the removed publish as a missing write (`REGRESSION`).

### Seeded invariant suites

These suites make random cases from a seed and check rules that must always hold. `cargo test` runs 500 seeds of each.

| Suite | Rule |
|---|---|
| `reproit-proxy`, `fuzz_invariants` | No parser panics. Only a real op tag leaves the SQL. A cut reply is never a complete capture |
| `reproit-capsule`, `fuzz_redact` | No planted secret reaches the Cloud metadata. A secret has one placeholder per capture |
| `reproit-cli`, `fuzz_show_bugreport` | No planted secret reaches the output of `show` or `bugreport` |
| `reproit-cli`, `fuzz_export` | No planted value reaches an exported file or its `show`. The file still answers each call of the app |
| `reproit-engine`, `dst_invariants` | No call lands in the wrong op. A late reply is kept |
| `reproit-engine`, `dst_no_wait` | A `start` that comes after the calls of its op loses none of them and mixes no ops |
| `reproit-cli`, `dst_replay` | A replay with no whole answer is never `fixed`. A refused key never exits 0 |

Run a deep soak of one suite:

```sh
REPROIT_DST_SEEDS=10000 cargo test -p reproit-proxy --test fuzz_invariants
```

A failure prints its seed. Repeat that case only:

```sh
REPROIT_DST_SEED=<seed> cargo test -p reproit-proxy --test fuzz_invariants
```

When a seed finds a bug, add the seed to the `regressions` list of the suite, and add a test with the fixed input. A seed makes another case after its generator changes.

## SQL Server live test

```sh
cargo test -p reproit-proxy --test mssql_live -- --nocapture
```

`crates/proxy/tests/mssql_live.rs` starts `mcr.microsoft.com/mssql/server:2022-latest` as `reproit-mssql-live-<pid>-<n>` (`--rm`), records through the proxy with a `tiberius` client, replays with no server, and records again with upstream TLS. It also runs two transactions at the same time.

- It skips with a message when Docker is missing or the image cannot be pulled.
- The image is x86_64 only, so the test also skips on other CPUs. Set `REPROIT_MSSQL_LIVE=1` to run it under emulation.
- The first run pulls about 1.5 GB, and the server needs about 20 seconds to start.
- The fake-server tests (`mssql_flow`, `codec_mssql`) need no Docker.

## Record overhead

```sh
uv run scripts/latency.py --calls 2000
```

The script measures microseconds over loopback, with 100 warmup calls. These numbers come from a quiet Linux host (Ryzen AI Max+ 395, Postgres 17.12, Redis 8.0.2):

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Overhead p99 |
|---|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 61 | 73 | +12 | +64 |
| Redis (`GET`) | 46 | 52 | +6 | +39 |
| HTTP (`GET`, 13-byte body) | 143 | 273 | +130 | +202 |

HTTP opens a new upstream connection per request, so most of its overhead is TCP connect.

### Real app under load

| Concurrency | Setup | Throughput (req/s) | p50 (ms) | p95 (ms) | p99 (ms) | Proxy CPU, RSS |
|---|---|---:|---:|---:|---:|---|
| 16 | Baseline | 1,520 | 9.8 | 13.6 | 46.1 | |
| 16 | Proxy | 1,224 (-19.4%) | 12.0 (+2.2) | 16.4 (+2.8) | 58.9 (+12.9) | 40% of a core, 13.6 MiB |
| 64 | Baseline | 1,384 | 42.8 | 111.0 | 153.4 | |
| 64 | Proxy | 1,149 (-17.0%) | 14.1 (-28.7) | 191.8 (+80.8) | 308.1 (+154.8) | 39% of a core, 13.6 MiB |

Test conditions:

- App: PawSome-Backend (FastAPI, one uvicorn worker, Postgres 17.12, Redis 7.4.9) on an NVIDIA GB10 Linux host.
- Request: `GET /matches/super-woof/remaining`, with one Postgres `SELECT` and one Redis `GET`.
- Load: `oha`, 15 s warmup, 3 interleaved 30 s runs per setting, medians. All runs had 0 errors.
- Baseline: the same app with the SDK and no proxy.
- Proxy: the default `reproit init` config, so no passing request is recorded. The Python SDK sends the ASGI `start` and `end` frames on an asyncio connection.

What the numbers show:

- The app worker is the bottleneck in every run. The proxy process uses less than half a core.
- The remaining cost is per-request SDK work in the app (ablations on the same host):
  - About 50 us in the middleware.
  - About 40 us in the asyncpg SQL tag.
  - About 18 us in the `REPROIT.OP` tag before each Redis command.
- A handler that does more work per request has a smaller percentage.
- At 64 connections p50 goes down, but p95 and p99 rise.
- In a 600 s run at 64 connections with `reproit` 0.2.0, proxy RSS grew from 13.4 to 14.7 MiB and then stayed flat.

## Limits

### Connections and TLS

| Area | Limit |
|---|---|
| Upstream TLS | Mozilla and system roots, or `[proxy] upstream_ca = "path/to/ca.pem"`. No client certificates |
| HTTP connections | Records up to 512 concurrent connections, then relays up to 4,096 more unrecorded |
| Idle | Idle connections close after `[proxy] idle_timeout_secs` (default 300) |

### HTTP/2 and gRPC

- h2c with prior knowledge and TLS ALPN `h2`, up to 128 open streams per connection.
- A stream over 4 MiB, and a stream whose response starts before its request ends (bidirectional gRPC), pass on unrecorded.
- A bad first frame relays the connection raw.
- Trace hops and h2c by `Upgrade` stay HTTP/1.1.
- Python `grpcio` computes a deadline from `time.time()`, which replay gives as recorded. So a call with `timeout=` fails with `DEADLINE_EXCEEDED` in replay.

### Postgres and MySQL

- Postgres: pipelined `Parse`/`Flush` (asyncpg) and cursors that send `Flush` after `Execute` (`pg-cursor`) work.
- MySQL: `COM_QUERY` and prepared statements only. `LOAD DATA LOCAL`, cursors, `COM_CHANGE_USER`, and long data relay unrecorded.
- MySQL TLS with `caching_sha2_password` needs server-cached fast auth.

### SQL Server

| Area | Behavior |
|---|---|
| Protocol | TDS 7.4 over TCP with SQL logins |
| Recorded | `SQLBatch`, RPC `sp_executesql` and named procedures, `TransactionManager` requests, and `Attention` |
| Transactions | A begin, commit, rollback, or savepoint has no tag. The proxy gives it to the operation of the transaction ([protocol.md](protocol.md#sql-server)) |
| Reply size | A reply over 4 MiB passes on unrecorded |
| Named instance | Refused |
| Login | The user and password are never stored. The capture holds only the reply of the server |

Record relays these unrecorded, and replay closes the connection:

- Prepared RPCs (`sp_prepare`, `sp_execute`, `sp_prepexec`), batched RPCs, and table-valued parameters.
- `text`, `ntext`, `image`, `sql_variant`, and CLR types in a parameter.

Bulk copy, MARS, Windows or Entra authentication (`SSPI`, `FedAuth`), and `Encrypt=Strict` fail open in record and close the connection in replay.

TLS:

- The app talks plain TDS to the proxy (`Encrypt=False` is forced in its URL).
- When the URL has `Encrypt=True`, the proxy sends `ENCRYPT_ON` upstream and wraps TLS in `PRELOGIN` packets as the protocol requires.
- `TrustServerCertificate=True` accepts any server certificate.
- Without `Encrypt` the upstream link is plain. `ENCRYPT_OFF` still encrypts the login, and a proxy cannot pass it through.

### MongoDB

- One host. `mongodb+srv://` and host lists are pinned to the primary at start, so a failover needs a restart.
- No `loadBalanced=true`.
- No compression, exhaust cursors, or X.509/AWS auth in replay.

### Brokers

- Only outbound publishes during a request. The job wrapper of the SDK records the messages that a consumer receives ([sdks.md](sdks.md#background-jobs)), not the proxy. A consumer connection fails open.
- A publish that the client sends after the request ends is not part of the capture. Flush or await the publish in the handler.
- NATS: no TLS (`tls_required` fails open).
- Kafka: one bootstrap broker, which must lead every partition that the app writes. Produce v3 to v8, no compression, no SASL.

### Jobs

- Replay waits up to `[app] request_timeout_ms` for the job.
- A job capture keeps the payload in its `job` field. A `reproit` binary that does not know the field replays the job with an empty payload.
