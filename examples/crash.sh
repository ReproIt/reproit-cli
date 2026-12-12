#!/usr/bin/env bash
# The crash acceptance test. A request that ends the process gives a capture
# that `reproit check` replays as still_fails, and as fixed after the fix.
# The app runs in Docker with a 256 MiB memory limit and its journal on a
# volume:
#
#   examples/crash.sh todo-axum
#   examples/crash.sh todo-express
#   examples/crash.sh todo-fastapi
#
# 1. A fatal panic, throw, or exception, a segfault, and an allocation past the memory
#    limit. The SDK uploads each capture at the next start from the journal
#    on the volume, or before the kill for memory pressure.
# 2. `docker kill -s KILL` during a request: a `crashed:unknown` capture and
#    one line at the next start.
# 3. `docker kill -s KILL` of the idle app: no capture and one line at the
#    next start.
set -euo pipefail

APP="${1:?usage: crash.sh todo-axum|todo-express|todo-fastapi}"
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
DIR="$EXAMPLES/$APP"
REPROIT="$ROOT/target/debug/reproit"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-crash.XXXXXX")"
COMPOSE=(docker compose -f "$EXAMPLES/crash/compose.yml")
# SOURCE is the source that the test copies and puts back. CRASH_FILE holds
# the `CRASH` lines that fix_route edits.
case "$APP" in
  todo-axum)
    SERVICE=axum FATAL=panic SOURCE=src CRASH_FILE=src/crash.rs APP_COMMAND="todo-axum" ;;
  todo-express)
    SERVICE=express FATAL=throw SOURCE=src CRASH_FILE=src/crash.ts
    APP_COMMAND="node src/server.ts" ;;
  todo-fastapi)
    # An exception in a worker thread, and a hook that then ends the process.
    SERVICE=fastapi FATAL=exception SOURCE=crash.py CRASH_FILE=crash.py
    APP_COMMAND="python -m reproit.serve main:app --host 0.0.0.0 --port 8080" ;;
  *) echo "unknown app $APP" >&2; exit 2 ;;
esac
URL="http://$SERVICE.reproit.localhost"

# shellcheck source=/dev/null
source "$DIR/acceptance-app.sh"
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; "${COMPOSE[@]}" logs --tail 30 "$SERVICE" >&2 || true; exit 1; }

cleanup() {
  "${COMPOSE[@]}" down -v >/dev/null 2>&1 || true
  [ -f "$WORK/reproit.toml.saved" ] && cp "$WORK/reproit.toml.saved" "$DIR/reproit.toml"
  restore_configs
  if [ -f "$WORK/reproit.toml.committed" ]; then
    cp "$WORK/reproit.toml.committed" "$DIR/reproit.toml"
  fi
  if [ -e "$WORK/$SOURCE" ]; then
    rm -rf "${DIR:?}/${SOURCE:?}"
    cp -R "$WORK/$SOURCE" "$DIR/$SOURCE"
  fi
  # On a Linux host the container writes the files of the mounted sink as
  # root, so only a container can remove them.
  if [ -d "$WORK/mounted" ]; then
    docker run --rm -v "$WORK/mounted:/mounted" "reproit-crash-$SERVICE" \
      sh -c 'rm -rf /mounted/*' >/dev/null
  fi
  rm -rf "${WORK:?}"
}
trap cleanup EXIT

cd "$ROOT"
cargo build -q -p reproit-cli
# An app with no sink of its own (todo-fastapi) reads the captures of its
# image from the same bucket on the host.
if ! grep -q '^\[sink\]' "$DIR/reproit.toml"; then
  cp "$DIR/reproit.toml" "$WORK/reproit.toml.committed"
  printf '\n[sink]\nurl = "s3://captures/%s"\nendpoint = "%s"\nregion = "us-east-1"\n' \
    "$APP" "http://minio.reproit.localhost" >> "$DIR/reproit.toml"
fi
# The image holds examples/crash/reproit-$SERVICE.toml, so it gets the key too.
seal_config "$DIR/reproit.toml"
seal_config "$EXAMPLES/crash/reproit-$SERVICE.toml"
cp -R "$DIR/$SOURCE" "$WORK/$SOURCE"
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
  "$REPROIT" bugs --captures --json | jq -r --arg r "GET /crash/$1" \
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

fix_route() { # route: the edit that fixes it. A comment starts with // or #.
  if [ "$1" = memory ]; then
    perl -pi -e 's/ALLOCATION_BYTES(;? +)(\/\/|#) CRASH memory/CHUNK_BYTES$1$2 fixed/' "$CRASH_FILE"
  else
    perl -pi -e "s/^(\\s*).*(\\/\\/|#) CRASH $1\$/\$1\$2 fixed/" "$CRASH_FILE"
  fi
  ! grep -q "CRASH $1\$" "$CRASH_FILE" || fail "no edit fixed /crash/$1 in $CRASH_FILE"
}

start() {
  "${COMPOSE[@]}" up -d "$SERVICE" >/dev/null
  wait_up
}

restart() {
  "${COMPOSE[@]}" start "$SERVICE" >/dev/null
  wait_up
}

start_line() { # the SDK line of the last start after a crash
  "${COMPOSE[@]}" logs "$SERVICE" 2>&1 |
    grep -o 'reproit: an earlier process ended without a clean exit: .*' | tail -1
}

# crash_case ROUTE: crash the app, restart it, find the capture, and replay it
# before and after the fix.
crash_case() {
  "${COMPOSE[@]}" down -v >/dev/null 2>&1
  start
  curl -s -m 30 -o /dev/null -w "  /crash/$1 answered %{http_code} in %{time_total} s\n" "$URL/crash/$1" || true
  wait_stopped
  restart
  local id kind before after
  id="$(wait_capture "$1")"
  kind="$("$REPROIT" bugs --captures --json | jq -r --arg id "$id" '.[] | select(.id == $id) | (.error // "") | split(" at ")[0]')"
  before="$(verdict "$id")"
  fix_route "$1"
  after="$(verdict "$id")"
  restore_source
  [ "$before" = still_fails ] && [ "$after" = fixed ] ||
    fail "/crash/$1 ($id, $kind): want still_fails then fixed, got $before then $after"
  pass "/crash/$1: capture $id ($kind), still_fails, then fixed after the fix"
}

clear_captures
for route in "$FATAL" segfault memory; do
  crash_case "$route"
done

# --- docker kill -s KILL during a request -----------------------------------
"${COMPOSE[@]}" down -v >/dev/null 2>&1
clear_captures
start
curl -s -m 30 -o /dev/null "$URL/crash/slow" &
sleep 2
docker kill -s KILL "$("${COMPOSE[@]}" ps -q "$SERVICE")" >/dev/null
wait || true
restart
ID="$(wait_capture slow)"
TYPE="$("$REPROIT" bugs --captures --json | jq -r --arg id "$ID" '.[] | select(.id == $id) | (.error // "") | split(" at ")[0]')"
# Decision 178: a crash with no fatal error is crashed:<kind>.
[ "$TYPE" = crashed:unknown ] || fail "docker kill gave $ID with error type $TYPE, want crashed:unknown"
LINE="$(start_line)"
[ "$LINE" = "reproit: an earlier process ended without a clean exit: 1 crash capture" ] ||
  fail "the start after a kill during a request printed: ${LINE:-no line}"
pass "docker kill -s KILL during a request: capture $ID ($TYPE) and one line at the next start"
# --- docker kill -s KILL of the idle app --------------------------------------
# The last health check of restart must end before the kill.
sleep 1
docker kill -s KILL "$("${COMPOSE[@]}" ps -q "$SERVICE")" >/dev/null
wait_stopped
restart
LINE="$(start_line)"
IDLE="reproit: an earlier process ended without a clean exit: no operation was in flight, so there is no crash capture"
[ "$LINE" = "$IDLE" ] || fail "the start after a kill of the idle app printed: ${LINE:-no line}"
[ "$(crash_ids slow | wc -l)" -eq 1 ] || fail "a kill of the idle app gave a capture"
pass "docker kill -s KILL of the idle app: no capture and one line at the next start"
# --- A dir sink on a mounted volume ------------------------------------------
# The container writes captures to a host directory mounted at /captures, and
# the host replays them from that directory.
"${COMPOSE[@]}" down -v >/dev/null 2>&1
mkdir -p "$WORK/mounted"
sed -e '/^\[sink\]/,/^$/d' "$EXAMPLES/crash/reproit-$SERVICE.toml" > "$WORK/mounted/container.toml"
printf '[sink]\nurl = "/captures"\npublic_key = "%s"\n' "$PUBLIC_KEY" \
  >> "$WORK/mounted/container.toml"
IMAGE="reproit-crash-$SERVICE"
RUN=(docker run -d --network reproit-examples_default --memory 256m --init
  -v "$WORK/mounted:/captures" -e REPROIT_CONFIG=/captures/container.toml)
while IFS= read -r pair; do RUN+=(-e "$pair"); done < <(
  "${COMPOSE[@]}" config --format json | jq -r --arg s "$SERVICE" \
    '.services[$s].environment | to_entries[] | "\(.key)=\(.value)"')
CONTAINER="$("${RUN[@]}" "$IMAGE" sh -c "$APP_COMMAND")"
in_container() { docker run --rm --network "container:$CONTAINER" curlimages/curl:8.11.1 -s "$@"; }
wait_in_container() {
  for _ in $(seq 1 60); do in_container -f -o /dev/null http://127.0.0.1:8080/health && return 0; sleep 0.5; done
  fail "the mounted-volume container did not start"
}
wait_in_container
in_container -m 10 -o /dev/null http://127.0.0.1:8080/crash/segfault || true
docker wait "$CONTAINER" >/dev/null
docker start "$CONTAINER" >/dev/null
wait_in_container
for _ in $(seq 1 50); do ls "$WORK/mounted/captures" 2>/dev/null | grep -q . && break; sleep 0.2; done
docker rm -f "$CONTAINER" >/dev/null
sed -e '/^\[sink\]/,/^$/d' reproit.toml > "$WORK/reproit.toml.host"
cp reproit.toml "$WORK/reproit.toml.saved"
{ cat "$WORK/reproit.toml.host"; printf '[sink]\nurl = "%s"\n' "$WORK/mounted"; } > reproit.toml
ID="$(crash_ids segfault | tail -1)"
VERDICT="$( [ -n "$ID" ] && verdict "$ID")"
cp "$WORK/reproit.toml.saved" reproit.toml
[ "$VERDICT" = still_fails ] || fail "dir sink on a mounted volume: ${ID:-no capture} gave ${VERDICT:-nothing}"
pass "dir sink on a mounted volume: capture $ID written in the container, replayed on the host as still_fails"
echo "crash: all checks passed for $APP"
