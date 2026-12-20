# Releasing

## CLI

Push a tag `v<version>`. `.github/workflows/release.yml` builds `reproit` for macOS arm64, Linux x86_64 and arm64, and Windows x86_64, and attaches the archives (`.tar.gz` and `.zip`), `SHA256SUMS`, `install.sh`, and `install.ps1` to the GitHub release.

## SDKs

The `publish-sdks` workflow publishes `@reproit/node` (npm), `reproit` (PyPI), `reproit-record`, `reproit-capsule`, and `reproit` (crates.io), and `Reproit` and `Reproit.EfCore` (NuGet). Each job tests its SDK, then publishes it.

Every registry trusts the workflow through GitHub OIDC (Trusted Publishing). The repository holds no registry tokens. Each registry has a trusted publisher for owner `ReproIt`, repository `reproit-cli`, and workflow `publish-sdks.yml`:

- npm: `@reproit/node`, Settings, Trusted Publisher, GitHub Actions, with `npm publish` allowed.
- PyPI: `reproit`, Settings, Publishing, GitHub.
- crates.io: Settings, Trusted Publishing, on each of the three crates.
- NuGet: `https://www.nuget.org/account/trustedpublishing`, a policy for `Reproit` and `Reproit.EfCore`. The `dotnet` job signs in with `NuGet/login@v1` as the policy owner.

If you rename the workflow file or move the repository, update every trusted publisher, or the publish fails. A fork runs the tests and publishes nothing.

Each release:

1. Run `scripts/bump-version.sh X.Y.Z`. It sets the version in `crates/cli/Cargo.toml`, the workspace `Cargo.toml` (also the `reproit-record` and `reproit-capsule` pins), `sdk/node/package.json`, `sdk/python/pyproject.toml`, and `sdk/dotnet/Directory.Build.props`. It also sets the version that each SDK sends in its control hello (`sdk/node/src/control.ts`, `sdk/python/src/reproit/_client.py`, `sdk/dotnet/Reproit/Control.cs`). Then it runs `scripts/check-versions.sh`.
2. Commit and push the version change.
3. Run the `publish-sdks` workflow: `gh workflow run publish-sdks.yml -f sdk=all`. The `verify` job runs `scripts/check-versions.sh` and stops the release if the versions differ.

The Rust job publishes three MIT crates in dependency order: `reproit-record`, then `reproit-capsule`, then `reproit` (its `edge` feature needs the other two). It waits 20 seconds between them so crates.io can index each one. The NuGet push uses `--skip-duplicate`, so a rerun after a partial failure is safe for NuGet. npm, PyPI, and crates.io refuse a version that is already published.

## Versions

Repro It follows SemVer. A patch release fixes bugs or security problems. A minor release adds features, SDKs, or protocols. 1.0.0 freezes the stable interface after production adoption.

The CLI and the SDKs share `MAJOR.MINOR`. The four SDKs (and `reproit-record` and `reproit-capsule`) always have the same version, the `[workspace.package]` version. The CLI (`crates/cli/Cargo.toml`) has its own version, and `scripts/check-versions.sh` requires the same `MAJOR.MINOR` as the SDKs and a patch that is not lower.

- A minor or major release, or any SDK change: bump everything in lockstep with `scripts/bump-version.sh X.Y.Z`.
- A CLI-only patch: run `scripts/bump-version.sh --cli X.Y.Z`, refresh `Cargo.lock`, and push the tag `vX.Y.Z`. Do not run `publish-sdks`. The release tag always matches the CLI version.
