# Releasing

## CLI

Push a tag `v<version>`. `.github/workflows/release.yml` builds `reproit` for macOS arm64 and Linux x86_64 and arm64, and attaches the archives, `SHA256SUMS`, and `install.sh` to the GitHub release.

## SDKs

Nothing is on npm, PyPI, crates.io, or NuGet yet. Do this once:

1. Reserve `@reproit/node` (npm org `reproit`), `reproit` (PyPI, crates.io), `Reproit` and `Reproit.EfCore` (NuGet).
2. Add the repository secrets `NPM_TOKEN`, `PYPI_TOKEN`, `CARGO_REGISTRY_TOKEN`, `NUGET_API_KEY`.

Each release:

1. Set the same version in `sdk/node/package.json`, `sdk/python/pyproject.toml`, the workspace `Cargo.toml`, and `sdk/dotnet/Reproit/Reproit.csproj`.
2. Run the `publish-sdks` workflow. Each job tests its SDK, then publishes. A job without its secret tests but does not publish.

The Rust `edge` feature depends on `reproit-record` and `reproit-capsule`, which are `publish = false` and licensed Elastic-2.0, while `reproit` is MIT. The crates.io job of `reproit` cannot succeed until both crates are published (with a license that fits) or the feature is dropped from the published crate.

Until the first publish, install from a checkout ([development.md](development.md#build-from-source)).
