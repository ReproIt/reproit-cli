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
# 4. SIGKILL of the app process only, with `reproit run` alive: a
#    `crashed:SIGKILL` capture during a request, no capture when idle, and
#    one supervisor line each time.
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
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; "${COMPOSE[@]}" logs --tail 30 "$SERVICE" >&2 || true; exit 1; }

cleanup() {
  "${COMPOSE[@]}" down -v >/dev/null 2>&1 || true
  [ -f "$WORK/reproit.toml.saved" ] && cp "$WORK/reproit.toml.saved" "$DIR/reproit.toml"
  restore_configs
  if [ -d "$WORK/src" ]; then
    rm -rf "${DIR:?}/src"
    cp -R "$WORK/src" "$DIR/src"
  fi
  rm -rf "${WORK:?}"
}
trap cleanup EXIT

cd "$ROOT"
cargo build -q -p reproit-cli
# The image holds examples/crash/reproit-$SERVICE.toml, so it gets the key too.
seal_config "$DIR/reproit.toml"
seal_config "$EXAMPLES/crash/reproit-$SERVICE.toml"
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
  kind="$("$REPROIT" bugs --captures --json | jq -r --arg id "$id" '.[] | select(.id == $id) | (.error // "") | split(" at ")[0]')"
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
TYPE="$("$REPROIT" bugs --captures --json | jq -r --arg id "$ID" '.[] | select(.id == $id) | (.error // "") | split(" at ")[0]')"
# Decision 178: a crash with no fatal error is crashed:<kind>.
[ "$TYPE" = crashed:unknown ] || fail "docker kill gave $ID with error type $TYPE, want crashed:unknown"
pass "docker kill -s KILL during a request: a crashed capture $ID at the next start"
# --- SIGKILL of the app process only, as trial 12 did -------------------------
# The supervisor stays up. A request in flight gives a crashed:SIGKILL
# capture, and an idle app gives no capture. Each kill gives one line.
kill_app() {
  # The app is the child of `reproit run`. The match reads the argv of the
  # parent. The pattern is built from `$r`, so the argv of this shell does
  # not match it, and its own helpers live.
  "${COMPOSE[@]}" exec -T "$SERVICE" sh -c 'r=reproit; for p in /proc/[0-9]*; do
    parent=$(cut -d" " -f4 "$p/stat" 2>/dev/null) || continue
    argv=$(tr "\0" " " < "/proc/$parent/cmdline" 2>/dev/null) || continue
    case "$argv" in "$r run "*|*"/$r run "*) kill -9 "${p#/proc/}";; esac
  done'
}
crash_line() { # the supervisor line of the last crash
  "${COMPOSE[@]}" logs "$SERVICE" 2>&1 | grep -o 'reproit run: the app ended with .*' | tail -1
}
"${COMPOSE[@]}" down -v >/dev/null 2>&1
clear_captures
start supervised
curl -s -m 30 -o /dev/null "$URL/crash/slow" &
sleep 2
kill_app
wait || true
wait_stopped
LINE="$(crash_line)"
[ "$LINE" = "reproit run: the app ended with SIGKILL: 1 crash capture" ] ||
  fail "a kill of the app during a request printed: ${LINE:-no line}"
ID="$(wait_capture slow)"
TYPE="$("$REPROIT" bugs --captures --json | jq -r --arg id "$ID" '.[] | select(.id == $id) | (.error // "") | split(" at ")[0]')"
[ "$TYPE" = crashed:SIGKILL ] || fail "a kill of the app gave $ID with error type $TYPE"
pass "SIGKILL of the app during a request: capture $ID ($TYPE) and one line"
"${COMPOSE[@]}" start "$SERVICE" >/dev/null
wait_up
# The last health check of wait_up must end before the kill.
sleep 1
kill_app
wait_stopped
LINE="$(crash_line)"
IDLE="reproit run: the app ended with SIGKILL: no operation was in flight, so there is no crash capture"
[ "$LINE" = "$IDLE" ] || fail "a kill of the idle app printed: ${LINE:-no line}"
pass "SIGKILL of the idle app: no capture and one line"
# --- A dir sink on a mounted volume ------------------------------------------
# The container writes captures to a host directory mounted at /captures, and
# the host replays them from that directory.
"${COMPOSE[@]}" down -v >/dev/null 2>&1
mkdir -p "$WORK/mounted"
sed -e '/^\[sink\]/,/^$/d' "$EXAMPLES/crash/reproit-$SERVICE.toml" > "$WORK/mounted/container.toml"
printf '[sink]\nkind = "dir"\nurl = "/captures"\npublic_key = "%s"\n' "$PUBLIC_KEY" \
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
{ cat "$WORK/reproit.toml.host"; printf '[sink]\nkind = "dir"\nurl = "%s"\n' "$WORK/mounted"; } > reproit.toml
ID="$(crash_ids segfault | tail -1)"
VERDICT="$( [ -n "$ID" ] && verdict "$ID")"
cp "$WORK/reproit.toml.saved" reproit.toml
[ "$VERDICT" = still_fails ] || fail "dir sink on a mounted volume: ${ID:-no capture} gave ${VERDICT:-nothing}"
pass "dir sink on a mounted volume: capture $ID written in the container, replayed on the host as still_fails"
echo "crash: all checks passed for $APP"
