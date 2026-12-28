#!/usr/bin/env bash
# Bump release versions.
# scripts/bump-version.sh X.Y.Z        sets the CLI and all SDKs to X.Y.Z (lockstep).
# scripts/bump-version.sh --cli X.Y.Z  sets only the CLI (crates/cli), for a CLI-only patch.
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
  echo "usage: scripts/bump-version.sh [--cli] <X.Y.Z>" >&2
  exit 2
}

cli_only=0
if [ "${1:-}" = "--cli" ]; then
  cli_only=1
  shift
fi
[ $# -eq 1 ] || usage
new="$1"
[[ "$new" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || usage

replace_first() {
  local file="$1" from="$2" to="$3"
  grep -qF -- "$from" "$file" || { echo "$file does not contain: $from" >&2; exit 1; }
  awk -v from="$from" -v to="$to" '
    !done && (i = index($0, from)) {
      $0 = substr($0, 1, i - 1) to substr($0, i + length(from)); done = 1
    }
    { print }
  ' "$file" > "$file.tmp" && mv "$file.tmp" "$file"
}

old_cli="$(awk '/^\[package\]/{p=1; next} /^\[/{p=0} p && /^version = "/{gsub(/^version = "|"$/, ""); print; exit}' crates/cli/Cargo.toml)"
[ -n "$old_cli" ] || { echo "could not read the version from crates/cli/Cargo.toml" >&2; exit 1; }
replace_first crates/cli/Cargo.toml "version = \"$old_cli\"" "version = \"$new\""

if [ "$cli_only" = 1 ]; then
  scripts/check-versions.sh
  echo "bumped CLI $old_cli -> $new (refresh Cargo.lock before committing)"
  exit 0
fi

old="$(awk '/^\[workspace\.package\]/{in_pkg=1; next} /^\[/{in_pkg=0} in_pkg && /^version = "/{gsub(/^version = "|"$/, ""); print; exit}' Cargo.toml)"
[ -n "$old" ] || { echo "could not read current version from Cargo.toml" >&2; exit 1; }

replace_first Cargo.toml "version = \"$old\"" "version = \"$new\""
replace_first Cargo.toml "reproit-record = { path = \"crates/record\", version = \"$old\" }" "reproit-record = { path = \"crates/record\", version = \"$new\" }"
replace_first Cargo.toml "reproit-capsule = { path = \"crates/capsule\", version = \"$old\" }" "reproit-capsule = { path = \"crates/capsule\", version = \"$new\" }"
replace_first sdk/node/package.json "\"version\": \"$old\"" "\"version\": \"$new\""
replace_first sdk/python/pyproject.toml "version = \"$old\"" "version = \"$new\""
replace_first sdk/dotnet/Directory.Build.props "<Version>$old</Version>" "<Version>$new</Version>"
replace_first sdk/node/src/control.ts "const SDK_VERSION = '$old';" "const SDK_VERSION = '$new';"
replace_first sdk/python/src/reproit/_client.py "VERSION = \"$old\"" "VERSION = \"$new\""
replace_first sdk/dotnet/Reproit/Control.cs "SdkVersion = \"$old\";" "SdkVersion = \"$new\";"
replace_first sdk/go/version.go "const Version = \"$old\"" "const Version = \"$new\""
java_control=sdk/java/src/main/java/com/reproit/internal/Control.java
replace_first "$java_control" "SDK_VERSION = \"$old\";" "SDK_VERSION = \"$new\";"
replace_first sdk/java/pom.xml "<version>$old</version>" "<version>$new</version>"
replace_first examples/java/pom.xml "<version>$old</version>" "<version>$new</version>"
replace_first docs/sdks.md "<version>$old</version>" "<version>$new</version>"
for mod in sdk/go/*/go.mod examples/go/go.mod; do
  # Only the lines of the SDK modules, which share this version.
  awk -v old=" v$old" -v new=" v$new" '
    /reproit-cli\/sdk\/go[^ ]* v/ { sub(old "$", new) } { print }
  ' "$mod" > "$mod.tmp" && mv "$mod.tmp" "$mod"
done

scripts/check-versions.sh
echo "bumped CLI $old_cli -> $new and SDKs $old -> $new (refresh lockfiles before committing)"
