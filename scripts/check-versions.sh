#!/usr/bin/env bash
# Verify every publishable crate and SDK shares the version in root Cargo.toml.
# Pass `--tag vX.Y.Z` to also assert the git release tag matches.
set -euo pipefail
cd "$(dirname "$0")/.."

want="$(awk '/^\[workspace\.package\]/{in_pkg=1; next} /^\[/{in_pkg=0} in_pkg && /^version = "/{gsub(/^version = "|"$/, ""); print; exit}' Cargo.toml)"
[ -n "$want" ] || { echo "could not read [workspace.package] version from Cargo.toml" >&2; exit 1; }

fail() { echo "version mismatch: $*" >&2; exit 1; }

node_ver="$(sed -n 's/^[[:space:]]*"version":[[:space:]]*"\([^"]*\)".*/\1/p' sdk/node/package.json | head -1)"
[ "$node_ver" = "$want" ] || fail "sdk/node/package.json has $node_ver, expected $want"

py_ver="$(awk '/^\[project\]/{p=1; next} /^\[/{p=0} p && /^version = "/{gsub(/^version = "|"$/, ""); print; exit}' sdk/python/pyproject.toml)"
[ "$py_ver" = "$want" ] || fail "sdk/python/pyproject.toml has $py_ver, expected $want"

dotnet_ver="$(sed -n 's/.*<Version>\([^<]*\)<\/Version>.*/\1/p' sdk/dotnet/Directory.Build.props | head -1)"
[ "$dotnet_ver" = "$want" ] || fail "sdk/dotnet/Directory.Build.props has $dotnet_ver, expected $want"

override="$(grep -rn '<Version>' sdk/dotnet --include='*.csproj' || true)"
[ -z "$override" ] || fail "individual .csproj must not override Directory.Build.props <Version>: $override"

for crate in crates/record/Cargo.toml crates/capsule/Cargo.toml sdk/rust/Cargo.toml; do
  grep -q '^version\.workspace = true$' "$crate" || fail "$crate must use version.workspace = true"
done

for dep in reproit-record reproit-capsule; do
  grep -q "^$dep = {.*version = \"$want\"" Cargo.toml || fail "Cargo.toml [workspace.dependencies] $dep must pin version = \"$want\""
done

if [ "${1:-}" = "--tag" ]; then
  tag="${2:-}"
  [ "$tag" = "v$want" ] || fail "tag $tag does not match Cargo.toml version v$want"
fi

echo "versions OK: $want"
