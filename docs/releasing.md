# Releasing

## The CLI

Push a tag `v<version>`. `.github/workflows/release.yml` builds `reproit` for macOS arm64 and
Linux x86_64 and arm64, and attaches the archives, `SHA256SUMS`, and `install.sh` to the GitHub
release. Users install with:

```sh
curl -fsSL https://github.com/ReproIt/reproit-cli/releases/latest/download/install.sh | sh
```

## The four shims

The package registries are not set up yet. Nothing is published to npm, PyPI, crates.io, or
NuGet until these steps are done once:

1. Reserve the names: `@reproit/node` (npm org `reproit`), `reproit` (PyPI), `reproit`
   (crates.io), `Reproit` and `Reproit.EfCore` (NuGet).
2. Add the repository secrets `NPM_TOKEN`, `PYPI_TOKEN`, `CARGO_REGISTRY_TOKEN`, and
   `NUGET_API_KEY`.
3. Set the same version in `sdk/node/package.json`, `sdk/python/pyproject.toml`, the workspace
   `Cargo.toml`, and `sdk/dotnet/Reproit/Reproit.csproj`.
4. Run the `publish-sdks` workflow (Actions, Run workflow). Each job runs the tests of its shim,
   then publishes it. A job whose secret is not set builds and tests but publishes nothing.

After the first publish, the one-line installs in the README work:

```sh
npm install @reproit/node
uv add reproit
cargo add reproit
dotnet add package Reproit
```

Until then, install a shim from a checkout of this repository. The paths are relative to
your app, with the checkout next to it as `../reproit-cli`. The README section "Build from
source" has the same commands:

```sh
(cd ../reproit-cli/sdk/node && npm ci && npm run build)   # once
npm install ../reproit-cli/sdk/node
uv add --editable ../reproit-cli/sdk/python
cargo add reproit --path ../reproit-cli/sdk/rust
dotnet add reference ../reproit-cli/sdk/dotnet/Reproit/Reproit.csproj
```
