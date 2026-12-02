#!/usr/bin/env bash
# A local npm registry (Verdaccio) for @reproit/sdk and its seven platform
# packages. examples/install-test.sh installs from it.
#
#   examples/registry/registry.sh start HOST   starts an empty registry on HOST
#                                              and prints its URL
#   examples/registry/registry.sh publish URL  stages the eight packages from
#                                              sdk-ts (dist/ and the prebuilt
#                                              files in native/) and publishes them
#   examples/registry/registry.sh stop HOST    removes the registry container
#
# HOST is local (this machine) or a host that `on` reaches (strix, dgx). The
# URL uses the first LAN address of HOST, so the other hosts, their
# containers, and the Windows VM can reach it. Docker picks the host port.
# Remote files go in ~/agent-work/reproit-registry/.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
NAME=reproit-registry
WORK=agent-work/reproit-registry
IMAGE=verdaccio/verdaccio:6

# Runs a shell script on HOST, from stdin.
run_on() {
  if [ "$1" = local ]; then bash -s; else on "$1" -; fi
}

start() {
  local host="$1" dir='$HOME/'"$WORK"
  if [ "$host" = local ]; then
    mkdir -p "$HOME/$WORK"
    cp "$ROOT/examples/registry/config.yaml" "$HOME/$WORK/"
  else
    on "$host" "mkdir -p ~/$WORK && cat >~/$WORK/config.yaml" <"$ROOT/examples/registry/config.yaml"
  fi
  run_on "$host" <<EOF
set -euo pipefail
docker rm -f $NAME >/dev/null 2>&1 || true
docker pull -q $IMAGE >/dev/null
docker run -d --name $NAME -p 4873 \
  -v "$dir/config.yaml:/verdaccio/conf/config.yaml:ro,z" $IMAGE >/dev/null
port=\$(docker port $NAME 4873/tcp | head -n 1 | sed 's/.*://')
if command -v ipconfig >/dev/null; then
  address=\$(ipconfig getifaddr en0 || ipconfig getifaddr en1)
else
  address=\$(hostname -I | cut -d' ' -f1)
fi
for attempt in \$(seq 1 30); do
  curl -sf "http://127.0.0.1:\$port/-/ping" >/dev/null && break
  [ "\$attempt" = 30 ] && { docker logs $NAME; exit 1; }
  sleep 1
done
echo "http://\$address:\$port"
EOF
}

publish() {
  local url="${1%/}"
  STAGE="$(mktemp -d)"
  trap 'rm -rf "${STAGE:?}"' EXIT
  (cd "$ROOT/sdk-ts" && npm run --silent build && node scripts/stage-packages.mjs "$STAGE" >/dev/null)
  # npm publish needs a token, and the registry accepts any for @reproit/*.
  local auth="--${url#*:}/:_authToken=local"
  # The platform packages go first, so the main package never names a
  # missing one.
  for dir in "$STAGE"/*/ "$STAGE/sdk"; do
    [ "$dir" = "$STAGE/sdk/" ] && continue
    (cd "$dir" && npm publish --registry "$url" "$auth" --loglevel=warn \
      && npm pack --dry-run --json 2>/dev/null | node -e '
        const [p] = JSON.parse(require("fs").readFileSync(0, "utf8"));
        const kb = (n) => `${Math.round(n / 1024)} KiB`;
        console.log(`published ${p.id}: ${kb(p.size)} packed, ${kb(p.unpackedSize)} unpacked`);')
  done
}

case "${1:-}" in
  start) start "${2:?usage: registry.sh start HOST}" ;;
  publish) publish "${2:?usage: registry.sh publish URL}" ;;
  stop) echo "docker rm -f $NAME >/dev/null && echo stopped" | run_on "${2:?usage: registry.sh stop HOST}" ;;
  *) echo "usage: registry.sh start HOST | publish URL | stop HOST" >&2; exit 2 ;;
esac
