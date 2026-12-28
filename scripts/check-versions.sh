#!/usr/bin/env bash
# Verify the release versions.
# The SDKs (reproit-record, reproit-capsule, sdk/rust, sdk/node, sdk/python, sdk/dotnet,
# sdk/go, sdk/java) all use the [workspace.package] version. The CLI (crates/cli) has its own version: same MAJOR.MINOR as
# the SDKs and a patch that is not lower, so a CLI-only patch release needs no SDK release.
# Usage: scripts/check-versions.sh [--sdk-only] [--tag vX.Y.Z]
# --tag checks that the git release tag matches the CLI version.
set -euo pipefail
cd "$(dirname "$0")/.."

sdk_only=0
tag=""
while [ $# -gt 0 ]; do
  case "$1" in
    --sdk-only) sdk_only=1; shift ;;
    --tag) [ $# -ge 2 ] || { echo "--tag needs a value" >&2; exit 2; }; tag="$2"; shift 2 ;;
    *) echo "usage: scripts/check-versions.sh [--sdk-only] [--tag vX.Y.Z]" >&2; exit 2 ;;
  esac
done

semver_re='^([0-9]+)\.([0-9]+)\.([0-9]+)(-[0-9A-Za-z.-]+)?$'

want="$(awk '/^\[workspace\.package\]/{in_pkg=1; next} /^\[/{in_pkg=0} in_pkg && /^version = "/{gsub(/^version = "|"$/, ""); print; exit}' Cargo.toml)"
[ -n "$want" ] || { echo "could not read [workspace.package] version from Cargo.toml" >&2; exit 1; }

fail() { echo "version mismatch: $*" >&2; exit 1; }

[[ "$want" =~ $semver_re ]] || fail "Cargo.toml [workspace.package] version $want is not X.Y.Z"
sdk_major="${BASH_REMATCH[1]}"; sdk_minor="${BASH_REMATCH[2]}"; sdk_patch="${BASH_REMATCH[3]}"

node_ver="$(sed -n 's/^[[:space:]]*"version":[[:space:]]*"\([^"]*\)".*/\1/p' sdk/node/package.json | head -1)"
[ "$node_ver" = "$want" ] || fail "sdk/node/package.json has $node_ver, expected $want"

py_ver="$(awk '/^\[project\]/{p=1; next} /^\[/{p=0} p && /^version = "/{gsub(/^version = "|"$/, ""); print; exit}' sdk/python/pyproject.toml)"
[ "$py_ver" = "$want" ] || fail "sdk/python/pyproject.toml has $py_ver, expected $want"

dotnet_ver="$(sed -n 's/.*<Version>\([^<]*\)<\/Version>.*/\1/p' sdk/dotnet/Directory.Build.props | head -1)"
[ "$dotnet_ver" = "$want" ] || fail "sdk/dotnet/Directory.Build.props has $dotnet_ver, expected $want"

# The version each SDK sends in its control hello. Match the exact text, so a stale one fails.
hello_check() { # file, grep flags, text
  grep -q"$2" -- "$3" "$1" || fail "$1 must send SDK version $want in its control hello ($3)"
}
hello_check sdk/node/src/control.ts xF "const SDK_VERSION = '$want';"
hello_check sdk/python/src/reproit/_client.py xF "VERSION = \"$want\""
hello_check sdk/dotnet/Reproit/Control.cs F "SdkVersion = \"$want\";"
hello_check sdk/go/version.go xF "const Version = \"$want\""
hello_check sdk/java/src/main/java/com/reproit/internal/Control.java F "SDK_VERSION = \"$want\";"

# The first <version> of the SDK POM is its own. In the example it is the one after <groupId>.
java_ver="$(sed -n 's/.*<version>\([^<]*\)<\/version>.*/\1/p' sdk/java/pom.xml | head -1)"
[ "$java_ver" = "$want" ] || fail "sdk/java/pom.xml has $java_ver, expected $want"
java_dep="$(grep -A2 '<groupId>com.reproit</groupId>' examples/java/pom.xml | sed -n 's/.*<version>\([^<]*\)<.*/\1/p')"
[ "$java_dep" = "$want" ] || fail "examples/java/pom.xml uses the SDK $java_dep, expected $want"

# Each Go module of this repository must require the others at the same version.
go_stale="$(grep -rnE 'reproit-cli/sdk/go[^ ]* v' sdk/go examples/go --include=go.mod | grep -vF " v$want" || true)"
[ -z "$go_stale" ] || fail "go.mod must require the SDK modules at v$want: $go_stale"

override="$(grep -rn '<Version>' sdk/dotnet --include='*.csproj' || true)"
[ -z "$override" ] || fail "individual .csproj must not override Directory.Build.props <Version>: $override"

for crate in crates/record/Cargo.toml crates/capsule/Cargo.toml sdk/rust/Cargo.toml; do
  grep -q '^version\.workspace = true$' "$crate" || fail "$crate must use version.workspace = true"
done

for dep in reproit-record reproit-capsule; do
  grep -q "^$dep = {.*version = \"$want\"" Cargo.toml || fail "Cargo.toml [workspace.dependencies] $dep must pin version = \"$want\""
done

if [ "$sdk_only" = 1 ]; then
  [ -z "$tag" ] || fail "--tag checks the CLI version and cannot be used with --sdk-only"
  echo "versions OK: SDKs $want"
  exit 0
fi

cli="$(awk '/^\[package\]/{p=1; next} /^\[/{p=0} p && /^version = "/{gsub(/^version = "|"$/, ""); print; exit}' crates/cli/Cargo.toml)"
[ -n "$cli" ] || fail "crates/cli/Cargo.toml must set an explicit version = \"X.Y.Z\" in [package]"
[[ "$cli" =~ $semver_re ]] || fail "crates/cli/Cargo.toml version $cli is not X.Y.Z"
cli_major="${BASH_REMATCH[1]}"; cli_minor="${BASH_REMATCH[2]}"; cli_patch="${BASH_REMATCH[3]}"

[ "$cli_major.$cli_minor" = "$sdk_major.$sdk_minor" ] \
  || fail "CLI $cli must have the same MAJOR.MINOR as the SDKs ($want)"
[ "$cli_patch" -ge "$sdk_patch" ] || fail "CLI patch in $cli must not be lower than the SDK patch in $want"

if [ -n "$tag" ]; then
  [ "$tag" = "v$cli" ] || fail "tag $tag does not match crates/cli/Cargo.toml version v$cli"
fi

echo "versions OK: CLI $cli, SDKs $want"
