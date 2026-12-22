# Repro It

Repro It makes production failures runnable and diagnosable locally, without a database, cache, or external APIs. Once fixed, save any failure as a regression check in CI so it stays fixed.

## Supported

| Category | Support |
|---|---|
| Languages | Node.js 24+, Python 3.12+ (ASGI, Django/WSGI), Rust, .NET 8 |
| Protocols | Postgres, MySQL, SQL Server (TDS 7.4), MongoDB, Redis, HTTP/HTTPS, HTTP/2, gRPC |
| Brokers | NATS (with JetStream), RabbitMQ (AMQP 0-9-1), Kafka: outbound publishes only |
| Background jobs | BullMQ, Celery, and other queue consumers and cron scripts, in all four languages: [docs/sdks.md](docs/sdks.md#background-jobs) |
| Serverless | AWS Lambda (Node.js, Python), Vercel Functions (Node.js), Cloudflare Workers, Vercel Edge. In process, no proxy: [docs/sdks.md](docs/sdks.md#aws-lambda-and-vercel-functions) and its [limits](docs/sdks.md#serverless-limits) |

## Install

```sh
curl -fsSL https://reproit.com/install.sh | sh
```

The Linux build is a static binary, so it runs on any distribution, Alpine included. In a Dockerfile, set `REPROIT_INSTALL_DIR=/usr/local/bin` so the binary is on `PATH`, and make `reproit proxy -- <app>` the entrypoint. It passes `SIGTERM` to the app and exits with the app's status.

On Windows, in PowerShell:

```powershell
irm https://reproit.com/install.ps1 | iex
```

Add the lightweight SDK (MIT) for your language:

```sh
npm install @reproit/node
uv add reproit
cargo add reproit
dotnet add package Reproit
```

## Quickstart

```sh
reproit init -- <your app command>
reproit proxy -- <your app command>
reproit list
reproit <id>
reproit keep <id> --name "checkout-bug"
reproit check
```

Use your normal start command, for example `uvicorn app:app --port 8000`. Replay gives the app a free port: it sets `PORT` and changes the port in `--port`, `-p`, `--bind`, `-b`, and `--urls`.

Start the proxy with `DATABASE_URL` and `REDIS_URL` set to your real servers. The proxy swaps them for its own ports in the app's environment:

```sh
DATABASE_URL=postgres://... REDIS_URL=redis://... reproit proxy -- node server.js
```

For brokers, also set `NATS_URL`, `AMQP_URL`, or `KAFKA_BROKERS` (one `host:port`). The proxy records the messages that a request publishes and replays their acks offline. For a queue worker, wrap the handler as a [background job](docs/sdks.md#background-jobs): replay then runs it with no queue.

Repeats of the same failure within 60 s are captured once (`[record] cooldown_secs`, 0 for load tests). When the proxy exits, it prints its health counters as one JSON line on stderr. SDK wiring snippets are in [docs/sdks.md](docs/sdks.md).

## What it does

- **Safe for production:** Redacts secrets, encrypts captures locally, and fails open so recording never breaks live traffic.
- **Debugger ready:** Pause on breakpoints in your IDE or local debugger with no timeouts.
- **Multi-service:** Replay failures that cross multiple services locally on one machine.
- **Prevent silent regressions:** Sample passing traffic, catch changed responses or missing writes in CI, and test feature-flag flips before rollout.
- **AI coding agents:** Connects to Claude Code and Codex over MCP so agents can reproduce and verify fixes offline.
- **Team sharing:** Sync encrypted captures and tickets (Slack, Linear, Jira) through Repro It Cloud.

## Examples

[Node.js](examples/node) | [Python](examples/python) | [Rust](examples/rust) | [.NET](examples/dotnet) | [Multi-service](examples/multi-service)

## Docs

- [SDK setup and concurrent traffic](docs/sdks.md)
- [Configuration reference](docs/config.md)
- [Deploying: Heroku, RDS, Neon, Atlas, Cloud Run, Kubernetes, GitLab CI](docs/deploying.md)
- [Debugging, behavioral checks, CI, and MCP](docs/verification.md)
- [Multi-service traces](docs/traces.md)
- [Repro It Cloud and notifications](docs/cloud-and-notifications.md)
- [Custom replies and fault injection](docs/answers.md)
- [Security and encryption](docs/security.md)
- [Protocol specification](docs/protocol.md)
- [Build from source, benchmarks, and limits](docs/development.md)
- [Real-world validation (Node.js, Python, Rust, .NET)](docs/real-world-validation.md)
- [Releasing](docs/releasing.md)

## License

CLI, engine, and proxy (`crates/cli`, `crates/engine`, `crates/proxy`): [Elastic-2.0](LICENSE).
Capture format and redaction (`crates/record`, `crates/capsule`) and the SDKs (`sdk/`): MIT.
