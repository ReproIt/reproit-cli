#!/usr/bin/env bash
# Builds the engine addon and the reproit CLI in release mode for every
# platform that @reproit/sdk ships, and puts them in sdk-ts/native/ under the
# names src/platform.ts looks for. scripts/stage-packages.mjs then makes one
# npm package per platform from them. Each target builds where it builds
# natively:
#
#   mac    darwin-arm64, darwin-x64 (this Mac, two Rust targets)
#   strix  linux-x64-gnu (rust:1-bookworm), linux-x64-musl (rust:1-alpine)
#   dgx    linux-arm64-gnu, linux-arm64-musl (the same images)
#   win    win32-x64 (the Windows VM)
#
# The gnu builds run in Debian bookworm, so they need glibc 2.36 or later,
# not the newer glibc of the build host. The musl addon links musl
# dynamically, because Node.js on Alpine loads it into a musl process.
#
# Every run builds a new version, 0.1.0-dev.<UTC time, YYYYMMDDHHMMSS>. The
# clock gives a number that never repeats and that grows, also when a
# registry starts again empty, so no two builds share a version. Every build
# gets it as REPROIT_VERSION, and native/VERSION keeps it for
# stage-packages.mjs. Next to each binary, native/reproit-<platform>.version
# names the version it was built with. To build a failed host again with the
# version of the other hosts, set REPROIT_VERSION to the one in native/VERSION.
#
# Usage: sdk-ts/scripts/prebuild.sh [mac] [strix] [dgx] [win]   (default: all)
# Remote hosts are reached with `on`. Their files go in
# ~/agent-work/reproit-step12-pack/ (PREBUILD_WORK can move it, and on
# Windows, WIN_DIR can).
set -euo pipefail

SDK="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$(dirname "$SDK")"
NATIVE="$SDK/native"
WORK="${PREBUILD_WORK:-agent-work/reproit-step12-pack}"
STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE:?}"' EXIT
REPROIT_VERSION="${REPROIT_VERSION:-0.1.0-dev.$(date -u +%Y%m%d%H%M%S)}"
[[ "$REPROIT_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] \
  || { echo "prebuild: REPROIT_VERSION $REPROIT_VERSION is not a version" >&2; exit 2; }
# The remote builds get the source with no .git, so the build id of
# `reproit --version` comes from here: the commit, and -dirty for a changed tree.
REPROIT_BUILD_ID="$(cd "$ROOT" && git rev-parse --short=12 HEAD)"
[ -z "$(cd "$ROOT" && git status --porcelain)" ] || REPROIT_BUILD_ID="$REPROIT_BUILD_ID-dirty"
export REPROIT_BUILD_ID
export REPROIT_VERSION CARGO_PROFILE_RELEASE_STRIP=symbols COPYFILE_DISABLE=1
echo "prebuild: version $REPROIT_VERSION, build $REPROIT_BUILD_ID"
HOSTS=("$@")
[ ${#HOSTS[@]} -gt 0 ] || HOSTS=(mac strix dgx win)

# The tracked and new files of the working tree, as a tar stream.
source_tar() {
  (cd "$ROOT" && git ls-files -co --exclude-standard -z | tar --no-mac-metadata --no-xattrs -cf - --null -T -)
}

# Puts STAGE/out/KEY/{reproit.node,reproit[.exe]} in native/.
place() {
  local key="$1" exe="${2:-}"
  local from="$STAGE/out/$key"
  # macOS kills a process that loads a signed file overwritten in place.
  rm -f "$NATIVE/reproit.$key.node" "$NATIVE/reproit-$key$exe"
  cp "$from/reproit.node" "$NATIVE/reproit.$key.node"
  cp "$from/reproit$exe" "$NATIVE/reproit-$key$exe"
  chmod 755 "$NATIVE/reproit-$key$exe"
  echo "$REPROIT_VERSION" >"$NATIVE/reproit-$key.version"
  echo "$REPROIT_VERSION" >"$NATIVE/VERSION"
}

build_mac() {
  local pair target key
  for pair in aarch64-apple-darwin:darwin-arm64 x86_64-apple-darwin:darwin-x64; do
    target="${pair%%:*}" key="${pair##*:}"
    (cd "$ROOT" && cargo build --release --locked --target "$target" -p reproit-node -p reproit-cli)
    mkdir -p "$STAGE/out/$key"
    cp "$ROOT/target/$target/release/libreproit_node.dylib" "$STAGE/out/$key/reproit.node"
    cp "$ROOT/target/$target/release/reproit" "$STAGE/out/$key/reproit"
  done
}

# One Linux host: a gnu and a musl build in parallel containers.
build_linux() {
  local host="$1" arch="$2"
  source_tar | on "$host" "rm -rf ~/$WORK/src ~/$WORK/out && mkdir -p ~/$WORK/src && tar -xf - -C ~/$WORK/src"
  on "$host" - <<EOF
set -euo pipefail
W=~/$WORK
build() {
  local variant="\$1" image="\$2" setup="\$3" flags="\$4"
  mkdir -p "\$W/target-\$variant" "\$W/registry-\$variant" "\$W/out/linux-$arch-\$variant"
  docker run --rm --network host --pull always -v "\$W/src:/src:ro,z" -v "\$W/target-\$variant:/target:z" \
    -v "\$W/registry-\$variant:/usr/local/cargo/registry:z" -v "\$W/out:/out:z" -w /src \
    -e CARGO_TARGET_DIR=/target -e CARGO_PROFILE_RELEASE_STRIP=symbols -e RUSTFLAGS="\$flags" \
    -e REPROIT_VERSION=$REPROIT_VERSION \
    -e REPROIT_BUILD_ID=$REPROIT_BUILD_ID \
    "\$image" sh -c "\$setup
      # The image toolchain, not the one rust-toolchain.toml would download.
      export RUSTUP_TOOLCHAIN=\\\$(rustup default | cut -d' ' -f1)
      cargo build --release --locked -p reproit-node -p reproit-cli \
        && cp /target/release/libreproit_node.so /out/linux-$arch-\$variant/reproit.node \
        && cp /target/release/reproit /out/linux-$arch-\$variant/reproit
      status=\\\$?
      chown -R \$(id -u):\$(id -g) /target /out /usr/local/cargo/registry 2>/dev/null
      exit \\\$status" >"\$W/build-\$variant.log" 2>&1
}
build gnu rust:1-bookworm true "" &
build musl rust:1-alpine "apk add --no-cache build-base cmake perl linux-headers >/dev/null" \
  "-C target-feature=-crt-static" &
fail=0
for job in \$(jobs -p); do wait "\$job" || fail=1; done
[ \$fail = 0 ] || { tail -n 30 "\$W"/build-*.log; exit 1; }
EOF
  on "$host" pull "~/$WORK/out" "$STAGE/$host"
  mkdir -p "$STAGE/out"
  cp -R "$STAGE/$host/out/." "$STAGE/out/"
}

#   on_win CMD: `on win CMD`. The guest sshd closes some connections before
#   login when other sessions are busy, and `on` then exits with 255. Only
#   that exit is tried again, at most three times. A failed command is not.
on_win() {
  local attempt status
  for attempt in 1 2 3; do
    status=0
    on win "$@" || status=$?
    [ "$status" = 255 ] || return "$status"
    echo "prebuild: the Windows ssh connection closed (attempt $attempt)" >&2
    sleep 20
  done
  return 255
}

# Copies a file from the Windows guest. `on` cannot pull from Windows, so the
# file comes back as base64 text, and its SHA-256 is compared.
fetch_win() {
  local remote="$1" local_file="$2" want got
  on_win "[Convert]::ToBase64String([IO.File]::ReadAllBytes(\"$remote\"))" >"$local_file.b64"
  tr -d '\r\n' <"$local_file.b64" | base64 -d >"$local_file"
  want="$(on_win "(Get-FileHash \"$remote\" -Algorithm SHA256).Hash" | tr -d '\r\n' | tr 'A-F' 'a-f')"
  got="$(shasum -a 256 "$local_file" | cut -d' ' -f1)"
  [ "$want" = "$got" ] || { echo "prebuild: $local_file is corrupt" >&2; return 1; }
}

build_win() {
  # WIN_DIR moves the work directory, for example to a drive with more room.
  local src="$STAGE/win/src" dir="${WIN_DIR:-\$HOME\\agent-work\\reproit-step12-pack}"
  local target="$dir\\target"
  mkdir -p "$src"
  source_tar | tar -xf - -C "$src"
  on_win "Remove-Item -Recurse -Force $dir\\src -ErrorAction SilentlyContinue; exit 0"
  on_win push "$src" "$dir"
  on_win "cd $dir\\src; \$env:CARGO_TARGET_DIR=\"$target\"; \$env:CARGO_PROFILE_RELEASE_STRIP='symbols'
    \$env:REPROIT_VERSION='$REPROIT_VERSION'
    \$env:REPROIT_BUILD_ID='$REPROIT_BUILD_ID'
    cargo build --release --locked -p reproit-node -p reproit-cli; exit \$LASTEXITCODE"
  mkdir -p "$STAGE/out/win32-x64"
  fetch_win "$target\\release\\reproit_node.dll" "$STAGE/out/win32-x64/reproit.node"
  fetch_win "$target\\release\\reproit.exe" "$STAGE/out/win32-x64/reproit.exe"
}

pids=()
for host in "${HOSTS[@]}"; do
  case "$host" in
    mac) build_mac >"$STAGE/mac.log" 2>&1 & ;;
    strix) build_linux strix x64 >"$STAGE/strix.log" 2>&1 & ;;
    dgx) build_linux dgx arm64 >"$STAGE/dgx.log" 2>&1 & ;;
    win) build_win >"$STAGE/win.log" 2>&1 & ;;
    *) echo "prebuild: unknown host $host" >&2; exit 2 ;;
  esac
  pids+=("$!:$host")
done
# The files of each host that finished are placed, so a failed host can be
# built again alone.
failed=0
mkdir -p "$NATIVE"
for entry in "${pids[@]}"; do
  host="${entry##*:}"
  if ! wait "${entry%%:*}"; then
    echo "prebuild: $host failed:" >&2
    tail -n 40 "$STAGE/$host.log" >&2
    failed=1
    continue
  fi
  case "$host" in
    mac) place darwin-arm64; place darwin-x64 ;;
    strix) place linux-x64-gnu; place linux-x64-musl ;;
    dgx) place linux-arm64-gnu; place linux-arm64-musl ;;
    win) place win32-x64 .exe ;;
  esac
  echo "prebuild: $host done"
done
ls -l "$NATIVE"
exit "$failed"
