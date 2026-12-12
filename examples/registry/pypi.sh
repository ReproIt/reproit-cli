#!/usr/bin/env bash
# A local Python package registry (pypiserver) for the reproit-sdk wheels.
# registry.sh publish calls it when it gets a third URL, so each build
# publishes its npm packages, its crates, and its wheels at one version.
#
#   examples/registry/pypi.sh start HOST           starts the registry on HOST
#                                                  and prints its URL
#   examples/registry/pypi.sh unpublished URL VER  exits 1 if the registry at
#                                                  URL has reproit-sdk VER
#   examples/registry/pypi.sh publish URL VER      uploads the wheels of VER
#                                                  from sdk-py/dist/
#   examples/registry/pypi.sh stop HOST            removes the container
#
# VER is the npm version, for example 0.1.0-dev.20261211093000. The wheels
# have the same version in the form of PEP 440, 0.1.0.dev20261211093000
# (sdk-py/scripts/wheels.sh --pep440 VER). sdk-py/scripts/wheels.sh builds
# them. Build every platform of a version before publish: a version is
# published only once, so a wheel that comes later needs a new version.
#
# HOST is local or a host that `on` reaches. The wheels stay in
# ~/agent-work/reproit-pypi-registry/packages/ on HOST when the registry
# starts again. Docker picks the host port. Uploads need no password, and the
# server refuses a file that it has. An app installs the SDK with
#
#   uv pip install --index-url URL/simple/ reproit-sdk==0.1.0.devN
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
NAME="${PYPI_REGISTRY_NAME:-reproit-pypi-registry}"
WORK="${PYPI_REGISTRY_WORK:-agent-work/reproit-pypi-registry}"
IMAGE=pypiserver/pypiserver:v2.4
PROJECT=reproit-sdk

run_on() {
  if [ "$1" = local ]; then bash -s; else on "$1" -; fi
}

start() {
  run_on "$1" <<EOF
set -euo pipefail
work="\$HOME/$WORK"
mkdir -p "\$work/packages"
if command -v ipconfig >/dev/null; then
  address=\$(ipconfig getifaddr en0 || ipconfig getifaddr en1)
else
  address=\$(hostname -I | cut -d' ' -f1)
fi
docker rm -f $NAME >/dev/null 2>&1 || true
docker pull -q $IMAGE >/dev/null
# The user of HOST owns the packages, so it can read and remove them.
# -a . -P . accepts uploads with no password. --disable-fallback gives 404
# for a project that is not here, instead of a redirect to pypi.org.
docker run -d --name $NAME -p 8080 --user "\$(id -u):\$(id -g)" \
  -v "\$work/packages:/data/packages:z" $IMAGE \
  run -p 8080 --server gunicorn -a . -P . --disable-fallback /data/packages >/dev/null
port=\$(docker port $NAME 8080/tcp | head -n 1 | sed 's/.*://')
for attempt in \$(seq 1 30); do
  curl -sf "http://127.0.0.1:\$port/health" >/dev/null && break
  [ "\$attempt" = 30 ] && { docker logs $NAME; exit 1; }
  sleep 1
done
echo "http://\$address:\$port"
EOF
}

# Puts the wheels of VER from sdk-py/dist/ in WHEELS. It stops when there is
# none, so a publish without wheels stops before any registry gets a file.
local_wheels() {
  local version
  version="$("$ROOT/sdk-py/scripts/wheels.sh" --pep440 "$1")"
  shopt -s nullglob
  WHEELS=("$ROOT/sdk-py/dist/reproit_sdk-$version"-*.whl)
  shopt -u nullglob
  if [ ${#WHEELS[@]} -eq 0 ]; then
    echo "pypi: sdk-py/dist/ has no wheel of $version. Run sdk-py/scripts/wheels.sh." >&2
    exit 1
  fi
}

# Exits 1 if the simple index at URL has a file of version VER, or if
# sdk-py/dist/ has no wheel of VER. A registry that gives neither the
# project page nor 404 stops it too.
unpublished() {
  local url="${1%/}" version code
  version="$("$ROOT/sdk-py/scripts/wheels.sh" --pep440 "$2")"
  local_wheels "$2"
  code=$(curl -s -o "$STAGE/index" -w '%{http_code}' --max-time 30 "$url/simple/$PROJECT/")
  case "$code" in
    404) ;;
    200)
      if grep -qF "reproit_sdk-$version-" "$STAGE/index"; then
        echo "pypi: $url has $PROJECT $version. A version is published only once." >&2
        exit 1
      fi
      ;;
    *) echo "pypi: $url gave $code for $PROJECT" >&2; exit 1 ;;
  esac
}

publish() {
  local url="${1%/}" wheel
  unpublished "$url" "$2"
  # pypiserver takes uploads with no password, and uv asks for one when it
  # has none, so it gets a placeholder.
  uv publish --publish-url "$url/" --username reproit --password local "${WHEELS[@]}"
  for wheel in "${WHEELS[@]}"; do
    echo "published $(basename "$wheel"): $(($(wc -c <"$wheel") / 1024)) KiB"
  done
}

STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE:?}"' EXIT
case "${1:-}" in
  start) start "${2:?usage: pypi.sh start HOST}" ;;
  unpublished) unpublished "${2:?usage: pypi.sh unpublished URL VER}" "${3:?}" ;;
  publish) publish "${2:?usage: pypi.sh publish URL VER}" "${3:?}" ;;
  stop) echo "docker rm -f $NAME >/dev/null && echo stopped" \
    | run_on "${2:?usage: pypi.sh stop HOST}" ;;
  *) echo "usage: pypi.sh start HOST | unpublished URL VER | publish URL VER | stop HOST" >&2
     exit 2 ;;
esac
