#!/usr/bin/env bash
# A local npm registry (Verdaccio) for @reproit/sdk and its seven platform
# packages. examples/install-test.sh installs from it.
#
#   examples/registry/registry.sh start HOST   starts the registry on HOST and
#                                              prints its URL
#   examples/registry/registry.sh publish URL CARGO_URL [PYPI_URL]
#                         stages the eight packages from sdk-ts (dist/ and the
#                         prebuilt files in native/) and publishes them, and
#                         publishes the reproit crates at the same version to
#                         the cargo registry at CARGO_URL (crates.sh). With
#                         PYPI_URL, it also publishes the reproit-sdk wheels
#                         of that version from sdk-py/dist/ (pypi.sh)
#   examples/registry/registry.sh stop HOST    removes the registry container
#
# HOST is local (this machine) or a host that `on` reaches (strix, dgx). The
# URL uses the first LAN address of HOST, so the other hosts, their
# containers, and the Windows VM can reach it. Docker picks the host port.
# Files go in ~/agent-work/reproit-registry/ on HOST. The packages stay in its
# storage/ directory when the registry starts again, and publish stops before
# it uploads anything if one of the eight versions is in the registry. So a
# version always names the same files. REGISTRY_NAME and REGISTRY_WORK change
# the container name and the directory, for a second registry on one host.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
NAME="${REGISTRY_NAME:-reproit-registry}"
WORK="${REGISTRY_WORK:-agent-work/reproit-registry}"
IMAGE=verdaccio/verdaccio:6

# Runs a shell script on HOST, from stdin.
run_on() {
  if [ "$1" = local ]; then bash -s; else on "$1" -; fi
}

start() {
  local host="$1" dir='$HOME/'"$WORK"
  if [ "$host" = local ]; then
    mkdir -p "$HOME/$WORK/storage"
    cp "$ROOT/examples/registry/config.yaml" "$HOME/$WORK/"
  else
    on "$host" "mkdir -p ~/$WORK/storage && cat >~/$WORK/config.yaml" <"$ROOT/examples/registry/config.yaml"
  fi
  run_on "$host" <<EOF
set -euo pipefail
docker rm -f $NAME >/dev/null 2>&1 || true
docker pull -q $IMAGE >/dev/null
# The user of HOST owns the storage, so it can read and remove the packages.
docker run -d --name $NAME -p 4873 --user "\$(id -u):\$(id -g)" \
  -v "$dir/storage:/verdaccio/storage:z" \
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
  local url="${1%/}" cargo_url="$2" pypi_url="${3:-}" version
  version="$(tr -d "[:space:]" <"$ROOT/sdk-ts/native/VERSION")"
  STAGE="$(mktemp -d)"
  trap 'rm -rf "${STAGE:?}"' EXIT
  (cd "$ROOT/sdk-ts" && npm run --silent build && node scripts/stage-packages.mjs "$STAGE" >/dev/null)
  unpublished "$url" "$STAGE"/*/package.json
  # All registries are checked before one gets a file, and the crates and
  # wheels go first, so a failed build leaves no npm version without them.
  "$ROOT/examples/registry/crates.sh" unpublished "$cargo_url" "$version"
  [ -z "$pypi_url" ] || "$ROOT/examples/registry/pypi.sh" unpublished "$pypi_url" "$version"
  "$ROOT/examples/registry/crates.sh" publish "$cargo_url" "$version"
  [ -z "$pypi_url" ] || "$ROOT/examples/registry/pypi.sh" publish "$pypi_url" "$version"
  # npm publish needs a token, and the registry accepts any for @reproit/*.
  # Each build is a prerelease, which npm publishes only with a tag. The tag
  # latest makes a plain `npm install @reproit/sdk` get the newest build.
  local auth="--${url#*:}/:_authToken=local"
  # The platform packages go first, so the main package never names a
  # missing one.
  for dir in "$STAGE"/*/ "$STAGE/sdk"; do
    [ "$dir" = "$STAGE/sdk/" ] && continue
    (cd "$dir" && npm publish --registry "$url" "$auth" --tag latest --loglevel=warn \
      && npm pack --dry-run --json 2>/dev/null | node -e '
        const [p] = JSON.parse(require("fs").readFileSync(0, "utf8"));
        const kb = (n) => `${Math.round(n / 1024)} KiB`;
        console.log(`published ${p.id}: ${kb(p.size)} packed, ${kb(p.unpackedSize)} unpacked`);')
  done
}

# Stops if the registry at URL has the name and version of a MANIFEST.
# A registry that gives neither the package nor 404 stops it too.
unpublished() {
  node --input-type=module - "$@" <<'EOF'
import { readFileSync } from "node:fs";

const [url, ...manifests] = process.argv.slice(2);
const taken = [];
for (const path of manifests) {
  const { name, version } = JSON.parse(readFileSync(path, "utf8"));
  const response = await fetch(`${url}/${name.replace("/", "%2f")}`, {
    signal: AbortSignal.timeout(30_000),
  });
  if (response.status === 404) continue;
  if (!response.ok) throw new Error(`${url} gave ${response.status} for ${name}`);
  if ((await response.json()).versions?.[version]) taken.push(`${name}@${version}`);
}
if (taken.length > 0) {
  console.error(`registry: ${url} has ${taken.join(", ")}. A version is published only once.`);
  console.error("registry: run sdk-ts/scripts/prebuild.sh to build a new version.");
  process.exit(1);
}
EOF
}

case "${1:-}" in
  start) start "${2:?usage: registry.sh start HOST}" ;;
  publish) publish "${2:?usage: registry.sh publish URL CARGO_URL [PYPI_URL]}" \
    "${3:?usage: registry.sh publish URL CARGO_URL [PYPI_URL]}" "${4:-}" ;;
  stop) echo "docker rm -f $NAME >/dev/null && echo stopped" | run_on "${2:?usage: registry.sh stop HOST}" ;;
  *) echo "usage: registry.sh start HOST | publish URL CARGO_URL [PYPI_URL] | stop HOST" >&2
     exit 2 ;;
esac
