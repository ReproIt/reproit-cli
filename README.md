# Repro It

Repro It turns a production failure into a local replay. After the fix, save the failure as a
CI check so it stays fixed. Replays need no database, cache, or external API.

## Install

```sh
curl -fsSL https://github.com/ReproIt/reproit-cli/releases/latest/download/install.sh | sh
```

The script installs `reproit` for macOS arm64 and Linux x86_64 or arm64, and checks the SHA-256
checksum. On other platforms, build from source with `cargo build --release -p reproit-cli`.

## Quickstart

Start your app with `reproit proxy`, then replay a failure.

```sh
reproit init -- uvicorn app:app --port 8000   # once per project
reproit proxy -- uvicorn app:app --port 8000  # record traffic
reproit list                                  # captured failures
reproit <id>                                  # replay one locally
reproit keep <id> --name "checkout-bug"       # keep it as a regression check
reproit check                                 # run the kept checks, for CI
```

Replay gives the app a free port. It sets `PORT` and rewrites `--port`, `-p`, `--bind`, `-b`,
and `--urls`.

## Language SDKs

The SDKs are thin shims that talk to the local proxy. They are not on npm, PyPI, crates.io, or
NuGet yet, so add them from `sdk/` or see [docs/sdks.md](docs/sdks.md). Examples for each
language are in [examples/](examples).

| Language | Web framework |
|---|---|
| Node.js 24+ | Express, Fastify, Next.js, Hono |
| Python 3.12+ | FastAPI, Starlette |
| Rust | Axum |
| .NET 8 | ASP.NET Core |

The proxy records Postgres, MySQL, MongoDB, Redis, and HTTP/HTTPS traffic.

## Docs

- [SDK setup](docs/sdks.md)
- [Debugging, CI, and MCP](docs/verification.md)
- [Multi-service traces](docs/traces.md)
- [Security and encryption](docs/security.md)
- [Build from source and limits](docs/development.md)

## License

CLI, engine, and proxy (`crates/cli`, `crates/engine`, `crates/proxy`): [Elastic-2.0](LICENSE).
Capture format and redaction (`crates/record`, `crates/capsule`) and the SDKs: MIT.
