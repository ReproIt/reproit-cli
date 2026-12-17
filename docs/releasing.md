# Releasing

## CLI

Push a tag `v<version>`. `.github/workflows/release.yml` builds `reproit` for macOS arm64 and Linux x86_64 and arm64, and attaches the archives, `SHA256SUMS`, and `install.sh` to the GitHub release.

## SDKs

Nothing is on npm, PyPI, crates.io, or NuGet yet. Do this once:

1. Reserve `@reproit/node` (npm org `reproit`), `reproit` (PyPI), `reproit`, `reproit-record`, and `reproit-capsule` (crates.io), `Reproit` and `Reproit.EfCore` (NuGet).
2. Add the repository secrets `NPM_TOKEN`, `PYPI_TOKEN`, `CARGO_REGISTRY_TOKEN`, `NUGET_API_KEY`.

Each release:

1. Set the same version in `sdk/node/package.json`, `sdk/python/pyproject.toml`, the workspace `Cargo.toml`, and `sdk/dotnet/Reproit/Reproit.csproj`.
2. Run the `publish-sdks` workflow. Each job tests its SDK, then publishes. A job without its secret tests but does not publish.

The Rust job publishes three MIT crates in dependency order: `reproit-record`, then `reproit-capsule`, then `reproit` (its `edge` feature needs the other two). It waits 20 seconds between them so crates.io can index each one.

Until the first publish, install from a checkout ([development.md](development.md#build-from-source)).

## Versions

Repro It follows SemVer. A patch release fixes bugs or security problems. A minor release adds features, SDKs, or protocols. 1.0.0 freezes the stable interface after production adoption.
