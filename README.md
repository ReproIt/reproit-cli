# Repro It

Repro It records a failed backend request and replays it on your machine, with no database, cache, or external API. Keep the fixed failure as a regression check, and CI replays it on every change.

Start in local dev or staging. Production capture is optional.

- **Record:** `reproit proxy` forwards traffic to your configured backends and records the supported I/O. It is in the request path. It is not a passive packet mirror.
- **Replay:** `reproit <id>` sends your configured backends and proxy-aware HTTP clients through the local proxy, which answers from the recording and opens no upstream sockets (`upstream_sockets: 0`). A client that ignores `HTTP_PROXY` can still reach the network. To block it in the kernel, run replay in a container with `--network=none`, as in [this example](examples/github-verify-issue-cap/).
- **Redaction:** Repro It redacts known secret patterns in captures. To share one, use [`reproit export`](#share-a-bug), which replaces the values.

## Quickstart

```bash
curl -fsSL https://reproit.com/install.sh | sh       # the reproit CLI
npm install @reproit/node                            # the SDK of your language
reproit init -- node server.js                       # writes .reproit/
```

Add the SDK to your app. This is Express with `pg`:

```js
import express from 'express';
import pg from 'pg';
import { expressMiddleware, expressErrors, instrumentPg } from '@reproit/node';

instrumentPg(pg);               // before the first query
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });

const app = express();
app.use(expressMiddleware());   // before your routes
// ... your routes, which query `pool` ...
app.use(expressErrors());       // after your routes
app.listen(process.env.PORT || 3000);
```

- **Database URL:** read it from `DATABASE_URL`. The proxy changes that variable, and `pg` does not read it without `connectionString`.
- **Port:** listen on `PORT`. Replay sets it to a free port.

Record a failure, then replay it offline:

```bash
DATABASE_URL=postgres://... reproit proxy -- node server.js   # record
reproit list                                                  # find the capture <id>
reproit show <id>                                             # the request and the database rows
reproit <id>                                                  # replay: still_fails
# fix the bug
reproit <id>                                                  # replay: fixed
reproit keep <id> --name "checkout-bug"                       # keep it as a check
reproit check                                                 # replay every kept check
```

Use your normal start command after `--`. `reproit init` saves it as `[app] command` in `.reproit/config.toml`, and replay starts the app with it.

**Migrations at startup:** replay starts your app with `REPROIT_MODE=replay`, and it has no database. A migration or a warmup query that runs when the app boots can make replay stop as `diverged` before the request starts. Run migrations in a separate step, or skip them in replay:

```js
if (process.env.REPROIT_MODE !== 'replay') await migrate();
```

See [startup and migrations](docs/sdks.md#startup-and-migrations).

On Windows, install the CLI in PowerShell with `irm https://reproit.com/install.ps1 | iex`.

## Share a bug

```bash
reproit export <id> --out bug.cap     # synthetic values, then a replay that checks the file
reproit show bug.cap                  # read all of it before you share it
reproit bug.cap                       # anyone with the app: no key, no account, no database
reproit bug.cap -- node server.js     # the same in a folder with no .reproit/config.toml
reproit bug.cap.txt                   # the name that a GitHub issue accepts also works
```

- **What it replaces:** every text in bodies, queries, SQL, and database and Redis replies, and also paths, hosts, IP addresses, and credentials. Equal values stay equal, and types, NULLs, and large numbers stay.
- **What stays:** column names, short numbers, and dates. See [exported files](docs/security.md#exported-files).
- **The bug needs a real value:** the export then exits 1. Keep only that value with `--keep-column discount_type` or `--keep-value PERCENT`. It becomes public.
- **Protocols:** HTTP, Postgres, MySQL, and Redis. Any other protocol, and a binary body, stops the export.
- **Maintainers:** the [GitHub workflow example](examples/github-verify-issue-cap) checks a file from an issue in a container with no network.

## Report a problem

```bash
reproit bugreport                          # versions, settings, and health counters
reproit bugreport <id> --out report.json   # also the shape of one capture
```

The report is JSON for a GitHub issue. It has no row values, parameters, header values, bodies, URLs, or secrets, and it works before the project is fully set up. SQL table and column names and HTTP header names stay. Read it before you share it. See [what the report holds](docs/security.md#bug-reports).

## Languages and platforms

| Language | Install | Frameworks |
|---|---|---|
| Node.js 24+ | `npm install @reproit/node` | [Express, Fastify, Koa, Hono, Next.js, Prisma 7](docs/sdks.md#setup) |
| Python 3.12+ | `uv add --python 3.12 reproit` | [FastAPI, Starlette, Django, other WSGI apps](docs/sdks.md#setup) |
| Rust | `cargo add reproit` | [Axum and other Tower services](docs/sdks.md#setup) |
| .NET 8 | `dotnet add package Reproit` | [ASP.NET Core, EF Core](docs/sdks.md#setup) |
| Go 1.24+ | `go get github.com/ReproIt/reproit-cli/sdk/go` | [`net/http`, chi, gin, pgx, gRPC](docs/sdks.md#go) |
| Java 17+ | Maven: `com.reproit:reproit` | [Spring Boot 3 and 4, Tomcat, Jetty, Undertow](docs/sdks.md#java) |

If `uv add` cannot resolve `reproit`, set `requires-python = ">=3.12"` in your `pyproject.toml`.

| Where it runs | Node.js | Python | Rust | .NET | Go | Java |
|---|---|---|---|---|---|---|
| Servers and containers | Yes | Yes | Yes | Yes | Yes | Yes |
| [Background jobs](docs/sdks.md#background-jobs) | Yes | Yes | Yes | Yes | Yes | Yes |
| [AWS Lambda](docs/sdks.md#aws-lambda-and-vercel-functions) | Yes | Yes | No | No | No | No |
| [Vercel Functions](docs/sdks.md#aws-lambda-and-vercel-functions) | Yes | No | No | No | No | No |
| [Cloudflare Workers](docs/sdks.md#cloudflare-workers-and-vercel-edge) | Yes | No | Yes, with the `edge` feature | No | No | No |
| [Vercel Edge](docs/sdks.md#vercel-edge) | Yes, not tested on Vercel | No | No | No | No | No |

Serverless functions and Workers record in process and need no proxy. They record fewer clients than the proxy does: see the [serverless limits](docs/sdks.md#serverless-limits).

## Protocols

| Protocol | Variable | Servers that speak it |
|---|---|---|
| Postgres | `DATABASE_URL` | Postgres, RDS, Supabase, Neon, CockroachDB |
| MySQL | `MYSQL_URL` | MySQL, MariaDB, PlanetScale |
| SQL Server (TDS 7.4) | `MSSQL_URL` | SQL Server |
| MongoDB | `MONGODB_URL` | MongoDB, MongoDB Atlas |
| Redis (RESP2, RESP3) | `REDIS_URL` | Redis, Valkey |
| HTTP/1.1 and HTTPS | Set by the proxy | REST APIs, Elasticsearch, DynamoDB |
| HTTP/2 and gRPC | Set by the proxy | gRPC services |
| NATS, with JetStream | `NATS_URL` | NATS |
| AMQP 0-9-1 | `AMQP_URL` | RabbitMQ |
| Kafka | `KAFKA_BROKERS` | Kafka, Redpanda |

- **Tested servers:** the test suite runs Postgres, MySQL, SQL Server, MongoDB, Redis, NATS, RabbitMQ, and Redpanda. The other servers use the same wire protocol, and the suite does not run them.
- **HTTP clients:** a client must use `HTTP_PROXY` and `HTTPS_PROXY`. The AWS SDK for JavaScript ignores them, so `reproit proxy` does not record its DynamoDB calls. `withLambda` does.
- **Brokers:** the proxy records the messages that a request publishes. The SDK records the messages that a [background job](docs/sdks.md#background-jobs) consumes.
- **Details:** see the [limits of each protocol](docs/development.md#limits).

## What you get

- **Encrypted captures.** Repro It redacts known secret patterns, then encrypts each capture with your key before it reaches a sink. See [what redaction does not find](docs/security.md#redaction).
- **Fail open.** A recording error does not fail your request. The app uses a backend directly if the proxy cannot record it.
- **Recorded data in one command.** `reproit show <id>` prints the request body and each recorded call with its decoded database rows or reply. It masks known secrets, and it does not start your app. Add `--json` for a program and `--full` for every row.
- **Debugger support.** `reproit <id> --debug` turns off the timeouts, so you can stop at breakpoints.
- **Regression checks.** `reproit check` finds a returned bug, a changed response, or a missing write. A bug check says `bug fixed`. A success check says `UNCHANGED`, which does not show that the behavior is correct.
- **Multi-service replay.** `reproit trace <trace_id>` replays one request across several services.
- **Coding agents.** `reproit mcp` gives Claude Code and Codex tools to read the recorded rows (`show`), replay a bug, and check a fix.

## Documentation

| Start | |
|---|---|
| [SDK setup](docs/sdks.md) | Frameworks, background jobs, hooks, serverless |
| [Deploying](docs/deploying.md) | Docker, Kubernetes, Heroku, managed databases, CI |
| [Verification](docs/verification.md) | Debugger, success checks, CI, MCP |
| [Cloud and notifications](docs/cloud-and-notifications.md) | Team sharing, API key scopes, Slack, Linear, Jira |

| Reference | |
|---|---|
| [Configuration](docs/config.md) | Every key of `.reproit/config.toml` |
| [Security](docs/security.md) | Keys, redaction, TLS, what Cloud can read |
| [Answers](docs/answers.md) | Custom replies and fault injection |
| [Traces](docs/traces.md) | Multi-service replay and tail capture |
| [Protocol](docs/protocol.md) | Control frames, wire proxies, exit codes |

| Project | |
|---|---|
| [Development](docs/development.md) | Build from source, benchmarks, limits |
| [Real-world validation](docs/real-world-validation.md) | Results on bugs in open-source apps |
| [Releasing](docs/releasing.md) | Release steps and version policy |

Runnable examples: [Node.js](examples/node), [Python](examples/python), [Rust](examples/rust), [.NET](examples/dotnet), [Go](examples/go), [Java](examples/java), [SQL Server with .NET](examples/mssql-dotnet), [multi-service](examples/multi-service), and [verify a capture from a GitHub issue](examples/github-verify-issue-cap).

## License

| Part | License |
|---|---|
| CLI, engine, and proxy (`crates/cli`, `crates/engine`, `crates/proxy`) | [Elastic-2.0](LICENSE) |
| SDKs (`sdk/`), capture format, and redaction (`crates/record`, `crates/capsule`) | [MIT](crates/record/LICENSE) (also in each SDK package) |
