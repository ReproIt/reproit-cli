# Repro It v2

Repro It replays a failed production request on your machine. You fix the bug, then you prove
the fix with the real request, offline, with no database, cache, or network.

v2 is a wire proxy plus thin shims. One Rust binary, `reproit`, runs local proxies for
Postgres, Redis, MySQL, MongoDB, and outbound HTTP. A small shim in the app (Node.js, Python,
Rust, or .NET) marks each inbound request and makes the clock, random values, UUIDs, and
environment reads deterministic. No native code goes into the app. Database drivers are not
patched, unless you turn on an opt-in SQL auto-tagger, which wraps only the query call.

## How it works

```text
app + shim --NDJSON over loopback--> reproit control server
app --HTTP_PROXY / DATABASE_URL / REDIS_URL / MYSQL_URL / MONGODB_URL--> reproit proxies
    --> real services (record only)
```

- Record (`reproit proxy`): the proxies forward every call and record the call and the reply.
  The shim reports each request start and end. A request that ends with status 500 or more,
  or with an unhandled exception, becomes a capture. A request that is open when the app
  process ends (crash, SIGKILL, OOM kill) becomes a `process_crashed` capture with the calls
  recorded before the end. Captures are redacted, encrypted (XChaCha20-Poly1305), and written
  to a local folder or an S3-compatible bucket. Every proxy or shim fault fails open: the app
  runs as if Repro It were absent.
- Replay (`reproit <id>`): the proxies answer from the capture and open no upstream socket.
  A call that the capture does not hold stops replay with a `diverged` result. The result
  names the call and gives the exact `--answer` command.

The full contract is in [docs/protocol.md](docs/protocol.md).

## Use

```sh
reproit init -- node server.js      # writes .reproit/config.toml and the local key
reproit proxy -- node server.js     # record: runs the app behind the proxies
reproit list [--kept|--all] [--json]   # list failed requests (or kept checks, or both)
reproit <id>                        # replay: still_fails, then fixed after your fix
reproit <id> --answer <call_key> answer.json   # give a reply for a new call
reproit keep <id>                   # keep the fixed replay as a check (commit .reproit/checks)
reproit check                       # in CI: PASS, or REGRESSION <id>
reproit remove <id>
reproit mcp                         # MCP server for coding agents
```

`init` writes `.reproit/local.key` (ignored by git). `reproit` finds it in development. In
production and CI, set `REPROIT_KEY` instead.

Add the shim to the app:

| Language | Package | Inbound | Outbound header | Deterministic values |
|---|---|---|---|---|
| Node.js | `sdk/node` (`@reproit/node`) | Express, Fastify | `fetch`, `http`, `https` | `Date`, `Math.random`, `crypto.randomUUID`, `env()` |
| Python | `sdk/python` (`reproit`) | ASGI (FastAPI, Starlette) | httpx, `urllib`, `http.client` | `time`, `datetime`, `random`, `uuid4`, `env()` |
| Rust | `sdk/rust` (`reproit`) | tower layer (axum) | `OutboundLayer`, `op_header()` | `time::now`, `rand::f64`, `uuid::new_v4`, `env` |
| .NET 8 | `sdk/dotnet` (`Reproit`) | ASP.NET Core middleware | `ReproitHandler` | `ReproitTimeProvider`, `NextDouble`, `NewGuid`, `Env` |

Each shim also has a SQL tagger (`tagSql`, `tag_sql`, `TagSql`) that adds
`/*reproit:<op>*/`, so that pooled connections are attributed exactly. The .NET package
`Reproit.EfCore` adds the tag to every EF Core command.

Opt-in auto-taggers add the tag to every query, so you need no `tagSql` calls. Without them,
two operations that query at the same time are ambiguous and their captures are dropped.
Node: `instrumentPg(pg)` once, before the first query. It covers `pg` pools and clients, class
config objects, and submitted query objects (`pg.Query`, `pg-cursor`, `pg-query-stream`).
Drizzle and Prisma's `@prisma/adapter-pg` call through them too (all are tested). Python:
`PgConnection`, `PgAsyncConnection` (psycopg 3, use `.connect(url)`), and `AsyncpgConnection`
(pass `connection_class=`).

MySQL uses the same SQL tag. For MongoDB, put the tag in the command's `comment` option:
`"reproit:<op>"`, or the output of `tagSql("")`. The proxy removes it before the server sees it.

When untagged calls make concurrent requests ambiguous, `reproit proxy` and `reproit list`
print a warning that names each protocol with untagged concurrent traffic.

## Notifications

`reproit proxy` can post each new capture to Slack, Linear, or Jira. Add the targets you want
to `.reproit/config.toml`. Secrets stay in environment variables: the config holds only their
names.

```toml
[notify]
slack_webhook_env = "SLACK_WEBHOOK_URL"   # the Slack incoming webhook URL is itself a secret

[notify.linear]
api_key_env = "LINEAR_API_KEY"
team_id = "your-team-id"

[notify.jira]
url = "https://your-site.atlassian.net"
project = "OPS"
email = "bot@example.com"
token_env = "JIRA_TOKEN"
```

A notice holds the method, path, status, and redacted error, and the command `reproit <id>`.
It never holds request bodies or headers. A failed post never stops recording.

## CI

`.github/workflows/reproit-check.yml` builds `reproit` and runs `reproit check` on each push
and pull request. Set the repository secret `REPROIT_KEY`.

## Claude Code

```sh
claude mcp add reproit -- reproit mcp
```

Or add this to `.mcp.json` in the project:

```json
{"mcpServers": {"reproit": {"command": "reproit", "args": ["mcp"]}}}
```

## Codex

Add this to `~/.codex/config.toml`:

```toml
[mcp_servers.reproit]
command = "reproit"
args = ["mcp"]
```

## Layout

| Path | Contents |
|---|---|
| `crates/record` | Capture schema, call keys, answers, control messages, strict validation |
| `crates/proxy` | Postgres v3, Redis RESP2/3, MySQL, MongoDB `OP_MSG`, HTTP/1.1 and CONNECT proxies (`WireProxy` trait) |
| `crates/engine` | Control server, capture assembly, matcher, redaction, sealing, local and S3 sinks |
| `crates/cli` | The `reproit` binary |
| `sdk/*` | The four shims, each with unit tests and one end-to-end golden test |
| `scripts` | `e2e-services.sh` (test Postgres and Redis), `latency.py`, `loc.sh` |

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings   # unsafe_code forbid, all + pedantic deny
cargo test --workspace                                  # includes the Rust e2e golden test
(cd sdk/node && npm install && npm test)
(cd sdk/python && uv run ruff check . && uv run mypy --strict src && uv run pytest -q)
(cd sdk/dotnet && dotnet format Reproit.sln --verify-no-changes \
  && dotnet build Reproit.sln -warnaserror && dotnet test Reproit.Tests)
```

Each SDK's golden test records a real failing request against a real Postgres, a real Redis,
and a local HTTP server. It then stops all three and checks this sequence: offline replay gives
`still_fails` with 0 upstream sockets, the fix gives `fixed`, `keep` succeeds, `check` gives
`PASS`, and after the fix is reverted, `check` gives `REGRESSION`.

The MySQL and MongoDB live tests start `mysql:8.4` and `mongo:8.0.4` in Docker, with host ports
that Docker picks, and stop them at the end. The upstream TLS tests put a TLS terminator with a
test CA in front of a real Postgres and Redis. The crash test SIGKILLs the app during a request,
then checks that offline replay gives `still_fails` and that the fix gives `fixed`.

## Size

`scripts/loc.sh` counts the physical lines of `.rs`, `.ts`, `.py`, and `.cs` files. It does not
count examples, build output, or dependencies.

| Component | Production | Tests | Total |
|---|---:|---:|---:|
| crates/record | 898 | 219 | 1117 |
| crates/proxy | 3950 | 1807 | 5757 |
| crates/engine | 1730 | 989 | 2719 |
| crates/cli | 2418 | 475 | 2893 |
| sdk/node | 598 | 520 | 1118 |
| sdk/python | 619 | 512 | 1131 |
| sdk/rust | 500 | 547 | 1047 |
| sdk/dotnet | 490 | 450 | 940 |
| scripts | 212 | 0 | 212 |
| **Total** | **11415** | **5519** | **16934** |

## Record-mode overhead

`uv run scripts/latency.py --calls 2000` builds the release binary, then starts a real Postgres
17 and Redis 8, a local HTTP server, and `reproit proxy`. It acts as a shim: it opens an
operation on the control socket, so each proxied call takes the full record path. It then times
each call direct and through the proxy, alternating the two. Results are microseconds over
loopback, 2,000 calls per protocol after 100 warmup calls.

Quiet host: AMD Ryzen AI Max+ 395, Linux, in a `postgres:17` container (Postgres 17.12, Redis
8.0.2) limited to 16 CPUs, host load average near 4 on 32 threads.

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Direct p99 | Proxied p99 | Overhead p99 |
|---|---:|---:|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 61 | 73 | +12 | 130 | 194 | +64 |
| Redis (`GET`) | 46 | 52 | +6 | 136 | 175 | +39 |
| HTTP (`GET`, 13-byte body) | 143 | 273 | +130 | 278 | 480 | +202 |

M1 Ultra Mac, while other apps kept the load average near 9. The load raises the p99 of direct
and proxied calls alike.

| Protocol | Direct p50 | Proxied p50 | Overhead p50 | Direct p99 | Proxied p99 | Overhead p99 |
|---|---:|---:|---:|---:|---:|---:|
| Postgres (`SELECT $1::int`) | 69 | 104 | +35 | 200 | 316 | +116 |
| Redis (`GET`) | 163 | 191 | +27 | 380 | 466 | +86 |
| HTTP (`GET`, 13-byte body) | 124 | 331 | +207 | 312 | 708 | +396 |

The HTTP proxy opens a new upstream connection for each request. It never sends a request
twice on a reused connection. Most of the HTTP overhead is that connect. The script does not
measure the MySQL and MongoDB proxies.

## Limits

- Attribution: a call without an op tag goes to the only request in flight. When two or more
  requests are in flight, an untagged call (for example any Redis command) makes all of them
  ambiguous. Ambiguous requests write no capture and are counted as `dropped_ambiguous`.
- Not supported: Postgres COPY, Redis pub/sub and push frames, HTTP/2, and WebSocket. A
  connection that uses one of these is relayed without recording.
- TLS to upstream Postgres (`sslmode=require` or stricter), Redis (`rediss://`), MySQL
  (`ssl-mode=REQUIRED` or stricter), and MongoDB (`tls=true`) uses the system roots. The app
  side stays plaintext on loopback. For a private CA, set
  `[proxy] upstream_ca = "path/to/ca.pem"`. Client certificates are not supported.
- MySQL: `COM_QUERY` and prepared statements are recorded. `LOAD DATA LOCAL`, cursors,
  `COM_CHANGE_USER`, long data, and packets of 4 MiB or more are relayed without recording.
  With upstream TLS, a `caching_sha2_password` login works only when the server has the
  password in its cache (fast authentication): the full exchange needs the app to send the
  password in clear text, and it does not do that to a plaintext proxy.
- Redaction covers headers, JSON fields, and a small regex pass on request and HTTP reply
  data. Call keys and database and cache bytes are not redacted, because replay needs them
  exact. Encryption protects them.
- In replay, a Postgres client that sends Flush and then waits before it sends Sync is not
  served.
- MongoDB: one host per URL (no `mongodb+srv://`, no host list). The app gets
  `directConnection=true`. Compression, exhaust cursors, and messages over 4 MiB are relayed
  without recording. Replay does not log in, so X.509 and AWS logins are not supported.
- Excluded by design: seeded database replay, on-disk crash journals, SQL-AST
  redaction, card-number detection, source rewriting, lockfile scanning, and native SDK
  packages.
