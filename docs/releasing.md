# Releasing

## Release checklist

A full release ships the CLI and the six SDKs.

1. Set the version:

   ```bash
   scripts/bump-version.sh X.Y.Z
   ```

2. Refresh the lockfiles:

   ```bash
   cargo update --workspace
   (cd sdk/node && npm install --package-lock-only)
   (cd sdk/python && uv lock)
   ```

3. Run local CI. Do not push before it passes:

   ```bash
   ./scripts/ci.sh
   ```

4. Run the Windows checks on Windows:

   ```bash
   powershell -ExecutionPolicy Bypass -File scripts\ci.ps1
   ```

5. Commit and push the version change.
6. Tag the release. The tag starts the CLI build:

   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

7. Publish the SDKs:

   ```bash
   gh workflow run publish-sdks.yml -f sdk=all
   ```

8. Release the Go modules with their tags. The workflow does not do it: see [Go](#go).

For a CLI-only patch, run `scripts/bump-version.sh --cli X.Y.Z` in step 1. Run `cargo update --workspace` in step 2, and skip steps 7 and 8.

## What the version script sets

`scripts/bump-version.sh X.Y.Z` sets the version in these files, then runs `scripts/check-versions.sh`:

| File | What |
|---|---|
| `crates/cli/Cargo.toml` | CLI version |
| `Cargo.toml` | Workspace version and the `reproit-record` and `reproit-capsule` pins |
| `sdk/node/package.json` | Package version |
| `sdk/python/pyproject.toml` | Package version |
| `sdk/dotnet/Directory.Build.props` | Package version |
| `sdk/node/src/control.ts` | Version in the control hello |
| `sdk/python/src/reproit/_client.py` | Version in the control hello |
| `sdk/dotnet/Reproit/Control.cs` | Version in the control hello |
| `sdk/go/version.go` | Version in the control hello |
| `go.mod` of each module in `sdk/go` | Version of the main Go module |
| `sdk/java/pom.xml`, `examples/java/pom.xml` | Package version |
| `sdk/java/src/main/java/com/reproit/internal/Control.java` | Version in the control hello |

## CLI release

A `v<version>` tag runs `.github/workflows/release.yml`:

- It builds `reproit` for macOS arm64, Linux x86_64 and arm64, and Windows x86_64.
- It checks that the tag matches the CLI version and attests build provenance.
- It attaches the archives (`.tar.gz` and `.zip`), checksums, `SHA256SUMS`, `install.sh`, and `install.ps1` to the GitHub release.

To verify an archive:

```bash
gh attestation verify <archive> --repo ReproIt/reproit-cli
```

## SDK release

The `publish-sdks` workflow tests each SDK, then publishes it. Its `verify` job runs `scripts/check-versions.sh` and stops the release if the versions differ.

| Registry | Packages |
|---|---|
| npm | `@reproit/node` |
| PyPI | `reproit` |
| crates.io | `reproit-record`, `reproit-capsule`, `reproit` |
| NuGet | `Reproit`, `Reproit.EfCore` |
| Maven Central | `com.reproit:reproit` |

- The Rust job publishes the three MIT crates in that order. The `edge` feature of `reproit` needs the other two. The job waits 20 seconds between them so that crates.io can index each one.
- The NuGet push uses `--skip-duplicate`, so a rerun after a partial failure is safe for NuGet.
- The Java job signs the package, uploads it to the Central Portal, and waits until Maven Central publishes it. `autoPublish` is on, so nobody has to approve the deployment.
- npm, PyPI, crates.io, and Maven Central refuse a version that is already published.

### Go

Go takes a module from a tag of this repository. Push the tag of the main module first, because the other three need it:

```bash
git tag sdk/go/vX.Y.Z
git push origin sdk/go/vX.Y.Z
for module in reproitpgx reproitredis reproitgrpc; do
  git tag "sdk/go/$module/vX.Y.Z"
  git push origin "sdk/go/$module/vX.Y.Z"
done
```

A Go version cannot be replaced after the module proxy has it. These tags do not start the CLI build.

### Java

To make the signed package without a publish, use your own GPG key:

```bash
cd sdk/java
mvn -P release clean verify -DskipTests
```

`mvn -P release package` makes the sources and Javadoc archives with no signature. Do not run `mvn -P release deploy`: it publishes, and Maven Central never deletes a version.

## Registry setup

Every registry except Maven Central trusts the workflow through GitHub OIDC (Trusted Publishing). The repository holds no tokens for them. Each trusted publisher names owner `ReproIt`, repository `reproit-cli`, and workflow `publish-sdks.yml`.

| Registry | Where to set it |
|---|---|
| npm | `@reproit/node`, Settings, Trusted Publisher, GitHub Actions, with `npm publish` allowed |
| PyPI | `reproit`, Settings, Publishing, GitHub |
| crates.io | Settings, Trusted Publishing, on each of the three crates |
| NuGet | `https://www.nuget.org/account/trustedpublishing`, a policy for `Reproit` and `Reproit.EfCore` |

Maven Central has no Trusted Publishing. The namespace `com.reproit` is verified with a DNS TXT record on `reproit.com`. The `java` job uses these repository secrets:

| Secret | What |
|---|---|
| `MAVEN_CENTRAL_USERNAME` | User name of a Central Portal user token |
| `MAVEN_CENTRAL_PASSWORD` | Password of the same token |
| `MAVEN_GPG_PRIVATE_KEY` | Release signing key, ASCII-armored |
| `MAVEN_GPG_PASSPHRASE` | Passphrase of the signing key |

Maven Central checks each signature against the public key servers. If you replace the key, publish the new public key to `keys.openpgp.org` and `keyserver.ubuntu.com` before the release.

The `dotnet` job signs in with `NuGet/login@v1` as the policy owner. If you rename the workflow file or move the repository, update every trusted publisher, or the publish fails. A fork runs the tests and publishes nothing.

## Version policy

Repro It follows SemVer.

| Release | Changes |
|---|---|
| Patch | Fixes bugs or security problems |
| Minor | Adds features, SDKs, or protocols |
| 1.0.0 | Freezes the stable interface after production adoption |

- The CLI and the SDKs share `MAJOR.MINOR`.
- The six SDKs, `reproit-record`, and `reproit-capsule` always have the same version, the `[workspace.package]` version.
- The CLI (`crates/cli/Cargo.toml`) has its own version. `scripts/check-versions.sh` requires the same `MAJOR.MINOR` as the SDKs and a patch that is not lower.
- A minor or major release, or any SDK change, bumps everything in lockstep.
- A CLI-only patch needs no SDK release. The release tag always matches the CLI version.
