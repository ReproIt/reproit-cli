#!/usr/bin/env bash
# The crash acceptance test. A request that ends the process gives a capture
# that `reproit check` replays as still_fails, and as fixed after the fix.
# The app runs in Docker with a 256 MiB memory limit and its journal on a
# volume:
#
#   examples/crash.sh todo-axum
#   examples/crash.sh todo-express
#
# 1. With `reproit run`: a fatal panic or throw, a segfault, and an
#    allocation past the memory limit. The supervisor uploads each capture.
# 2. Without `reproit run`: the same crashes. The SDK uploads each capture
#    at the next start, from the journal on the volume.
# 3. `docker kill -s KILL` during a request: a `crashed` capture at the next
#    start.
set -euo pipefail

APP="${1:?usage: crash.sh todo-axum|todo-express}"
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
DIR="$EXAMPLES/$APP"
REPROIT="$ROOT/target/debug/reproit"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-crash.XXXXXX")"
COMPOSE=(docker compose -f "$EXAMPLES/crash/compose.yml")
case "$APP" in
  todo-axum) SERVICE=axum FATAL=panic APP_COMMAND="todo-axum" ;;
  todo-express) SERVICE=express FATAL=throw APP_COMMAND="node src/server.ts" ;;
  *) echo "unknown app $APP" >&2; exit 2 ;;
esac
URL="http://$SERVICE.reproit.localhost"

# shellcheck source=/dev/null
source "$DIR/acceptance-app.sh"

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; "${COMPOSE[@]}" logs --tail 30 "$SERVICE" >&2 || true; exit 1; }

cleanup() {
  "${COMPOSE[@]}" down -v >/dev/null 2>&1 || true
  if [ -d "$WORK/src" ]; then
    rm -rf "${DIR:?}/src"
    cp -R "$WORK/src" "$DIR/src"
  fi
  rm -rf "${WORK:?}"
}
trap cleanup EXIT

cd "$ROOT"
cargo build -q -p reproit-cli
cp -R "$DIR/src" "$WORK/src"
"$EXAMPLES/services/dev" >/dev/null
eval "$("$EXAMPLES/services/dev" env)"
# The proxy answers 502 until it routes to a new MinIO, so retry.
for _ in $(seq 1 50); do
  status="$(curl -s -o /dev/null -w "%{http_code}" --aws-sigv4 "aws:amz:$AWS_REGION:s3" \
    --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" -X PUT "$S3_ENDPOINT/captures")"
  [ "$status" = 200 ] || [ "$status" = 409 ] && break
  sleep 0.2
done
build_app
REPROIT_REVISION="$(git rev-parse HEAD)"
export REPROIT_REVISION
"${COMPOSE[@]}" build -q "$SERVICE"
cd "$DIR"

crash_ids() { # route: capture IDs for the route, oldest first
  "$REPROIT" list --json | jq -r --arg r "GET /crash/$1" \
    '[.[] | select(.route == $r)] | sort_by(.captured_at_ms) | .[].id'
}

clear_captures() {
  for route in "$FATAL" segfault memory slow; do
    crash_ids "$route" | while read -r id; do "$REPROIT" remove "$id" >/dev/null; done
  done
}

wait_up() {
  # The proxy can still route to the old container for a moment, so the
  # app must answer three times in a row.
  local good=0
  for _ in $(seq 1 300); do
    if curl -s -f -o /dev/null "$URL/health"; then good=$((good + 1)); else good=0; fi
    [ "$good" -ge 3 ] && return 0
    sleep 0.2
  done
  fail "$SERVICE did not start"
}

wait_stopped() {
  local container
  container="$("${COMPOSE[@]}" ps -aq "$SERVICE")"
  for _ in $(seq 1 150); do
    [ "$(docker inspect -f '{{.State.Running}}' "$container")" = "false" ] && return 0
    sleep 0.2
  done
  fail "$SERVICE did not stop: $(docker inspect -f '{{.State.Status}} {{.State.OOMKilled}} {{.State.StartedAt}}' "$container")"
}

wait_capture() { # route: prints the newest capture ID of the route
  local id=""
  for _ in $(seq 1 60); do
    id="$(crash_ids "$1" | tail -1)"
    [ -n "$id" ] && { echo "$id"; return 0; }
    sleep 0.5
  done
  fail "no capture for /crash/$1"
}

verdict() { # id
  "$REPROIT" check --json "$1" | jq -r '.[0].verdict' || true
}

fix_route() { # route: the edit that fixes it
  if [ "$1" = memory ]; then
    perl -pi -e 's/ALLOCATION_BYTES; \/\/ CRASH memory/CHUNK_BYTES; \/\/ fixed/' src/crash.*
  else
    perl -pi -e "s/^(\\s*).*\\/\\/ CRASH $1\$/\$1\\/\\/ fixed/" src/crash.*
  fi
}

start() { # supervised|unsupervised
  local command=""
  [ "$1" = unsupervised ] && command="$APP_COMMAND"
  AXUM_COMMAND="${command:-reproit run -- todo-axum}" \
    EXPRESS_COMMAND="${command:-reproit run -- node src/server.ts}" \
    "${COMPOSE[@]}" up -d "$SERVICE" >/dev/null
  wait_up
}

# crash_case MODE ROUTE: crash the app, find the capture, replay it before and
# after the fix.
crash_case() {
  "${COMPOSE[@]}" down -v >/dev/null 2>&1
  start "$1"
  curl -s -m 30 -o /dev/null -w "  /crash/$2 answered %{http_code} in %{time_total} s\n" "$URL/crash/$2" || true
  wait_stopped
  if [ "$1" = unsupervised ]; then
    "${COMPOSE[@]}" start "$SERVICE" >/dev/null
    wait_up
  fi
  local id kind before after
  id="$(wait_capture "$2")"
  kind="$("$REPROIT" list --json | jq -r --arg id "$id" '.[] | select(.id == $id) | (.error // "") | split(" at ")[0]')"
  before="$(verdict "$id")"
  fix_route "$2"
  after="$(verdict "$id")"
  restore_source
  [ "$before" = still_fails ] && [ "$after" = fixed ] ||
    fail "$1 /crash/$2 ($id, $kind): want still_fails then fixed, got $before then $after"
  pass "$1 /crash/$2: capture $id ($kind), still_fails, then fixed after the fix"
}

clear_captures
for mode in supervised unsupervised; do
  for route in "$FATAL" segfault memory; do
    crash_case "$mode" "$route"
  done
done

# --- docker kill -s KILL during a request -----------------------------------
"${COMPOSE[@]}" down -v >/dev/null 2>&1
start supervised
curl -s -m 30 -o /dev/null "$URL/crash/slow" &
sleep 2
docker kill -s KILL "$("${COMPOSE[@]}" ps -q "$SERVICE")" >/dev/null
wait || true
"${COMPOSE[@]}" start "$SERVICE" >/dev/null
wait_up
ID="$(wait_capture slow)"
TYPE="$("$REPROIT" list --json | jq -r --arg id "$ID" '.[] | select(.id == $id) | (.error // "") | split(" at ")[0]')"
[ "$TYPE" = crashed ] || fail "docker kill gave $ID with error type $TYPE, want crashed"
pass "docker kill -s KILL during a request: a crashed capture $ID at the next start"
echo "crash: all checks passed for $APP"
