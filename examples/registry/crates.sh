#!/usr/bin/env bash
# A local cargo registry (Kellnr) for the reproit crates: the Rust SDK and
# the four crates it depends on. registry.sh publish calls it, so each build
# publishes its npm packages and its crates at one version (decision 237).
#
#   examples/registry/crates.sh start HOST           starts the registry on
#                                                    HOST and prints its URL
#   examples/registry/crates.sh unpublished URL VER  exits 1 if one crate has
#                                                    version VER at URL
#   examples/registry/crates.sh publish URL VER      publishes the five crates
#                                                    at version VER
#   examples/registry/crates.sh stop HOST            removes the container
#
# HOST is local or a host that `on` reaches. The registry keeps its index
# and crates in ~/agent-work/reproit-cargo-registry/storage/ on HOST, so a
# restart keeps every version. It listens on port 4874, because Kellnr must
# know its own URL. start writes a publish token to token/ in that folder,
# and publish reads it from REPROIT_CARGO_TOKEN. An app gets the crates with
# this cargo config (the reproit dependency that init writes names crates.io):
#
#   [registries.reproit]
#   index = "sparse+URL/api/v1/crates/"
#   [patch.crates-io]
#   reproit = { version = "VER", registry = "reproit" }
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
NAME=reproit-cargo-registry
WORK=agent-work/reproit-cargo-registry
PORT=4874
IMAGE=ghcr.io/kellnr/kellnr:6
# Dependencies first: a crate is published after the crates it names.
CRATES=(reproit-record reproit-wire-postgres reproit-wire-mysql reproit-engine reproit)

run_on() {
  if [ "$1" = local ]; then bash -s; else on "$1" -; fi
}

start() {
  run_on "$1" <<EOF
set -euo pipefail
work="\$HOME/$WORK"
mkdir -p "\$work/storage"
umask 077
[ -s "\$work/token" ] || head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' >"\$work/token"
[ -s "\$work/admin-password" ] \
  || head -c 18 /dev/urandom | od -An -tx1 | tr -d ' \n' >"\$work/admin-password"
if command -v ipconfig >/dev/null; then
  address=\$(ipconfig getifaddr en0 || ipconfig getifaddr en1)
else
  address=\$(hostname -I | cut -d' ' -f1)
fi
docker rm -f $NAME >/dev/null 2>&1 || true
docker pull -q $IMAGE >/dev/null
# The user of HOST owns the storage, so it can read and remove the crates.
docker run -d --name $NAME --restart unless-stopped -p $PORT:8000 \
  --user "\$(id -u):\$(id -g)" -v "\$work/storage:/var/lib/kellnr:z" \
  -e KELLNR_ORIGIN__HOSTNAME="\$address" -e KELLNR_ORIGIN__PORT=$PORT \
  -e KELLNR_SETUP__ADMIN_TOKEN="\$(cat "\$work/token")" \
  -e KELLNR_SETUP__ADMIN_PWD="\$(cat "\$work/admin-password")" \
  -e KELLNR_REGISTRY__MAX_CRATE_SIZE=50 $IMAGE >/dev/null
for attempt in \$(seq 1 30); do
  curl -sf "http://127.0.0.1:$PORT/api/v1/crates/config.json" >/dev/null && break
  [ "\$attempt" = 30 ] && { docker logs $NAME; exit 1; }
  sleep 1
done
echo "http://\$address:$PORT"
EOF
}

# Exits 1 if the sparse index at URL lists version VER of one crate. A
# registry that gives neither the index file nor 404 stops it too.
unpublished() {
  local url="${1%/}" version="$2" taken=() name path code
  for name in "${CRATES[@]}"; do
    # The sparse index path of a name with four or more characters.
    path="${name:0:2}/${name:2:2}/$name"
    code=$(curl -s -o "$STAGE/index" -w '%{http_code}' --max-time 30 \
      "$url/api/v1/crates/$path")
    case "$code" in
      404) ;;
      200) grep -q "\"vers\":\"$version\"" "$STAGE/index" && taken+=("$name@$version") ;;
      *) echo "crates: $url gave $code for $name" >&2; exit 1 ;;
    esac
  done
  if [ ${#taken[@]} -gt 0 ]; then
    echo "crates: $url has ${taken[*]}. A version is published only once." >&2
    exit 1
  fi
}

publish() {
  local url="${1%/}" version="$2" src="$STAGE/src" args=()
  : "${REPROIT_CARGO_TOKEN:?set REPROIT_CARGO_TOKEN to the token in ~/$WORK/token}"
  unpublished "$url" "$version"
  mkdir -p "$src"
  (cd "$ROOT" && git ls-files -co --exclude-standard -z \
    | tar --no-mac-metadata --no-xattrs -cf - --null -T -) | tar -xf - -C "$src"
  # In the staged copy only: the build version, publish to this registry,
  # and the reproit crates from this registry at exactly this version.
  sed -e "s/^version = \"[^\"]*\"$/version = \"$version\"/" \
    -e 's/^publish = false$/publish = ["reproit"]/' \
    -e "s|^\(reproit[-a-z]* = { path = \"[^\"]*\"\) }|\1, version = \"=$version\", registry = \"reproit\" }|" \
    "$ROOT/Cargo.toml" >"$src/Cargo.toml"
  for name in "${CRATES[@]}"; do args+=(-p "$name"); done
  # The CLI and SDK test suites verify this source, so the upload skips
  # a second build. The stranger check builds the crates from the registry.
  CARGO_REGISTRIES_REPROIT_INDEX="sparse+$url/api/v1/crates/" \
    CARGO_REGISTRIES_REPROIT_TOKEN="$REPROIT_CARGO_TOKEN" \
    cargo publish --manifest-path "$src/Cargo.toml" --registry reproit --no-verify \
    --allow-dirty "${args[@]}"
}

STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE:?}"' EXIT
case "${1:-}" in
  start) start "${2:?usage: crates.sh start HOST}" ;;
  unpublished) unpublished "${2:?usage: crates.sh unpublished URL VER}" "${3:?}" ;;
  publish) publish "${2:?usage: crates.sh publish URL VER}" "${3:?}" ;;
  stop) echo "docker rm -f $NAME >/dev/null && echo stopped" | run_on "${2:?usage: crates.sh stop HOST}" ;;
  *) echo "usage: crates.sh start HOST | unpublished URL VER | publish URL VER | stop HOST" >&2
     exit 2 ;;
esac
