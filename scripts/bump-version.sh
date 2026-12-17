#!/usr/bin/env bash
# Update the single-source version across Cargo.toml and all four SDK manifests.
set -euo pipefail
cd "$(dirname "$0")/.."

new="${1:-}"
[[ "$new" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || {
  echo "usage: scripts/bump-version.sh <X.Y.Z>" >&2
  exit 2
}

old="$(awk '/^\[workspace\.package\]/{in_pkg=1; next} /^\[/{in_pkg=0} in_pkg && /^version = "/{gsub(/^version = "|"$/, ""); print; exit}' Cargo.toml)"
[ -n "$old" ] || { echo "could not read current version from Cargo.toml" >&2; exit 1; }

replace_first() {
  local file="$1" from="$2" to="$3"
  awk -v from="$from" -v to="$to" '
    !done && index($0, from) { sub(from, to); done=1 }
    { print }
  ' "$file" > "$file.tmp" && mv "$file.tmp" "$file"
}

replace_first Cargo.toml "version = \"$old\"" "version = \"$new\""
replace_first Cargo.toml "reproit-record = { path = \"crates/record\", version = \"$old\" }" "reproit-record = { path = \"crates/record\", version = \"$new\" }"
replace_first Cargo.toml "reproit-capsule = { path = \"crates/capsule\", version = \"$old\" }" "reproit-capsule = { path = \"crates/capsule\", version = \"$new\" }"
replace_first sdk/node/package.json "\"version\": \"$old\"" "\"version\": \"$new\""
replace_first sdk/python/pyproject.toml "version = \"$old\"" "version = \"$new\""
replace_first sdk/dotnet/Directory.Build.props "<Version>$old</Version>" "<Version>$new</Version>"

scripts/check-versions.sh
echo "bumped $old -> $new (refresh lockfiles before committing)"
