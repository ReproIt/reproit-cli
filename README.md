# Repro It

When a backend request fails in production, Repro It captures everything around it so you can replay the exact bug on your laptop in milliseconds, without running a database, cache, or external APIs. Fix the code, verify the fix offline, and save the capture as a CI check so the bug stays fixed.

## Install

```sh
curl -fsSL https://github.com/ReproIt/reproit-cli/releases/latest/download/install.sh | sh
```

Add the lightweight SDK (MIT) to your app:

```sh
npm install @reproit/node        # Node.js 24+
uv add reproit                   # Python 3.12+
cargo add reproit                # Rust
dotnet add package Reproit       # .NET 8
```

## Quickstart

```sh
reproit init -- node server.js           # create .reproit/config.toml and local encryption key
reproit proxy -- node server.js          # run your app and record failures
reproit list                             # see captured failures
reproit <id>                             # replay the failure offline
reproit keep <id> --name "checkout-bug"  # save the fixed case as a regression check
reproit check                            # run all saved checks in CI
```

## What it does

- **Works across your stack:** Captures Postgres, MySQL, MongoDB, Redis, and outbound HTTP/HTTPS calls without modifying your database drivers.
- **Safe for production:** Redacts secrets, encrypts captures locally (`XChaCha20-Poly1305`), and fails open so recording never breaks live traffic.
- **Interactive debugging:** Run `reproit <id> --debug -- node --inspect-brk=9229 server.js` to pause on breakpoints in VS Code, `debugpy`, or `lldb` with no timeouts.
- **Multi-service failures:** Replay a bug that crossed multiple services on one machine with `reproit trace <trace_id>`.
- **Catch silent regressions:** Sample passing requests, check response and write diffs in CI, and test feature-flag flips offline before rollout.
- **Works with AI coding agents:** Connect Claude Code or Codex over MCP (`reproit mcp`) so agents can reproduce and verify fixes on their own.
- **Team sharing:** Sync encrypted captures to Repro It Cloud with Slack, Linear, and Jira ticket tracking (`reproit init --cloud`).

## Starter examples

[Node.js](examples/node) | [Python](examples/python) | [Rust](examples/rust) | [.NET](examples/dotnet) | [Multi-service](examples/multi-service)

## Docs

- [SDK setup and concurrent traffic](docs/sdks.md)
- [Debugging, behavioral checks, CI, and MCP](docs/verification.md)
- [Multi-service traces](docs/traces.md)
- [Repro It Cloud and notifications](docs/cloud-and-notifications.md)
- [Custom replies and fault injection](docs/answers.md)
- [Security and encryption](docs/security.md)
- [Protocol specification](docs/protocol.md)
- [Build from source, benchmarks, and limits](docs/development.md)
- [Real-world FastAPI validation](docs/real-world-validation.md)
- [Releasing](docs/releasing.md)

## License

CLI and engine (`crates/`): [Elastic-2.0](LICENSE). SDKs (`sdk/`): MIT.
