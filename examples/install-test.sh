#!/usr/bin/env bash
# The install test of @reproit/sdk: a Node.js user with no Rust toolchain
# installs the SDK from a registry, gets only the platform package of the
# machine, records a failing request, and replays it with `npx -p @reproit/sdk reproit check`.
# It runs examples/install-test.mjs in clean node:22 and node:22-alpine
# containers on strix (x64) and dgx (arm64), with the Node.js of the Windows
# VM, and with the Node.js of this Mac. Hosts are reached with `on`.
#
# It installs exactly VERSION with an empty npm cache, and checks that the
# CLI help lists each flag that README.md names.
#
# Usage: REGISTRY=URL VERSION=V examples/install-test.sh [strix] [dgx] [win] [mac]
#        (default: strix dgx win)
# INSTALL_WORK moves the work directory on strix and dgx.
# Publish to the registry first:
#   sdk-ts/scripts/prebuild.sh                   (V is in sdk-ts/native/VERSION)
#   examples/registry/registry.sh start dgx      (prints URL)
#   examples/registry/crates.sh start dgx        (prints CARGO_URL)
#   examples/registry/registry.sh publish URL CARGO_URL
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK="${INSTALL_WORK:-agent-work/reproit-step12-pack/install}"
STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE:?}"' EXIT
HOSTS=("$@")
[ ${#HOSTS[@]} -gt 0 ] || HOSTS=(strix dgx win)

REGISTRY="${REGISTRY:?set REGISTRY to the URL that examples/registry/registry.sh start printed}"
VERSION="${VERSION:?set VERSION to the version to test, for example from sdk-ts/native/VERSION}"
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] \
  || { echo "install-test: VERSION $VERSION is not a version" >&2; exit 2; }
mkdir -p "$STAGE/install"
cp "$ROOT/examples/install-test.mjs" "$ROOT/README.md" "$STAGE/install/"

# The guest sshd closes some connections before login when other sessions
# are busy, and `on` then exits with 255. Only that exit is tried again.
on_win() {
  local attempt status
  for attempt in 1 2 3; do
    status=0
    on win "$@" || status=$?
    [ "$status" = 255 ] || return "$status"
    sleep 20
  done
  return 255
}

failed=0
for host in "${HOSTS[@]}"; do
  case "$host" in
    strix | dgx)
      on "$host" "rm -rf ~/${WORK:?} && mkdir -p ~/$WORK"
      on "$host" push "$STAGE/install" "~/$(dirname "$WORK")" >/dev/null
      for image in node:22 node:22-alpine; do
        echo "== $host $image"
        # :z relabels the directory for SELinux hosts. The image has Node.js
        # and npm, and the test stops if it finds a Rust toolchain. The host
        # network needs no Docker bridge, which a firewalld fault can break.
        on "$host" "docker run --rm --pull always --network host -e NPM_CONFIG_UPDATE_NOTIFIER=false \
          -v ~/$WORK:/test:ro,z $image \
          sh -c '! command -v cargo && ! command -v rustc && node /test/install-test.mjs $REGISTRY $VERSION /tmp/work'" \
          || failed=1
      done
      ;;
    win)
      echo "== win"
      # WIN_DIR moves the work directory, as in sdk-ts/scripts/prebuild.sh.
      local_dir="${WIN_DIR:-\$HOME\\agent-work\\reproit-step12-pack}"
      on_win "Remove-Item -Recurse -Force $local_dir\\install -ErrorAction SilentlyContinue; exit 0"
      on_win push "$STAGE/install" "$local_dir" >/dev/null
      # The app goes inside the work directory: the AppContainer cannot read
      # a project outside it (decision 43). The VM builds Rust, so its Rust
      # toolchain is taken off PATH for the test.
      on_win "cd $local_dir\\install
        \$env:PATH = (\$env:PATH -split ';' | Where-Object { \$_ -notmatch 'cargo' }) -join ';'
        if (Get-Command cargo -ErrorAction SilentlyContinue) { exit 3 }
        node install-test.mjs $REGISTRY $VERSION $local_dir\\install\\work; \
        exit \$LASTEXITCODE" || failed=1
      ;;
    mac)
      echo "== mac"
      node "$STAGE/install/install-test.mjs" "$REGISTRY" "$VERSION" "$STAGE/work" || failed=1
      ;;
    *) echo "install-test: unknown host $host" >&2; exit 2 ;;
  esac
done
[ "$failed" = 0 ] && echo "install-test: all passed" || { echo "install-test: FAILED" >&2; exit 1; }
