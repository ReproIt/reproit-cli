#!/bin/sh
# Installs the reproit binary from GitHub Releases and verifies its SHA-256 checksum.
#   curl -fsSL https://github.com/ReproIt/reproit-cli/releases/latest/download/install.sh | sh
# REPROIT_VERSION picks a release tag (default: the latest release).
# REPROIT_INSTALL_DIR picks the folder (default: $HOME/.local/bin).
# REPROIT_DOWNLOAD_BASE replaces the GitHub download URL, for a mirror.
set -eu

repo="${REPROIT_REPO:-ReproIt/reproit-cli}"
version="${REPROIT_VERSION:-latest}"
dir="${REPROIT_INSTALL_DIR:-$HOME/.local/bin}"

fail() {
  echo "reproit install: $*" >&2
  exit 1
}

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) target=aarch64-apple-darwin ;;
  Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
  Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-gnu ;;
  *) fail "no release build for $(uname -s) $(uname -m). Build from source: cargo build --release -p reproit-cli" ;;
esac

if [ "$version" = latest ]; then
  # The latest/download redirect names the tag, which is part of the archive name.
  url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")"
  version="${url##*/}"
  case "$version" in v*) ;; *) fail "cannot find the latest release of $repo" ;; esac
fi
base="${REPROIT_DOWNLOAD_BASE:-https://github.com/$repo/releases/download}/$version"
archive="reproit-$version-$target.tar.gz"

tmp="$(mktemp -d)"
trap 'rm -rf "${tmp:?}"' EXIT
echo "downloading $archive"
curl -fsSL -o "$tmp/$archive" "$base/$archive" || fail "cannot download $base/$archive"
curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || fail "cannot download SHA256SUMS"

want="$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")"
[ -n "$want" ] || fail "SHA256SUMS has no line for $archive"
if command -v sha256sum >/dev/null 2>&1; then
  got="$(sha256sum "$tmp/$archive" | awk '{ print $1 }')"
else
  got="$(shasum -a 256 "$tmp/$archive" | awk '{ print $1 }')"
fi
[ "$got" = "$want" ] || fail "checksum mismatch for $archive: got $got, expected $want"

tar xzf "$tmp/$archive" -C "$tmp"
mkdir -p "$dir"
install -m 0755 "$tmp/reproit-$version-$target/reproit" "$dir/reproit"
echo "installed reproit $version to $dir/reproit (SHA-256 verified)"
case ":$PATH:" in *":$dir:"*) ;; *) echo "add $dir to your PATH" ;; esac
