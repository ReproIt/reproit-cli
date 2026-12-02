#!/usr/bin/env bash
# The acceptance test of build step 11, "Finding bugs", against one example
# app and live services.
#
#   examples/finding-bugs.sh todo-axum
#   examples/finding-bugs.sh todo-express
#
# 1. A route that catches an error, logs it, and answers 200 gives a failure
#    that replays as still_fails. With error_logs = false it gives none.
# 2. A repeated success uploads once, a new path uploads, and the budget per
#    interval still holds.
# 3. Bug D: a NULL coupon discount from the database. `reproit diff` names
#    `discount` for one failure and for its error identity. The redacted
#    email shows as different, with no value.
# 4. `reproit want`: two instances, only one has the request, on each sink
#    kind. It returns a capture that replays. An unknown request ID gives
#    "no instance had" within the wait.
set -euo pipefail

APP="${1:?usage: finding-bugs.sh todo-axum|todo-express}"
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
DIR="$EXAMPLES/$APP"
REPROIT="$ROOT/target/debug/reproit"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-finding.XXXXXX")"
PORT="${PORT:-18390}"
PIDS=()

# shellcheck source=/dev/null
source "$DIR/acceptance-app.sh"
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"
case "$APP" in
  todo-axum) APP_START=("$ROOT/target/debug/todo-axum") ;;
  todo-express) APP_START=(node src/server.ts) ;;
  *) echo "unknown app $APP" >&2; exit 2 ;;
esac

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }
now_ms() { echo $(($(date +%s) * 1000)); }

stop_all() {
  for pid in ${PIDS[@]+"${PIDS[@]}"}; do kill "$pid" 2>/dev/null || true; done
  for pid in ${PIDS[@]+"${PIDS[@]}"}; do wait "$pid" 2>/dev/null || true; done
  PIDS=()
}
cleanup() {
  stop_all
  cp "$WORK/reproit.toml" "$DIR/reproit.toml"
  restore_configs
  rm -rf "${WORK:?}"
}

# start PORT [NAME=VALUE...]: starts one instance in record mode.
start() {
  local port="$1"
  shift
  (cd "$DIR" && exec env REPROIT_MODE=record PORT="$port" "$@" "${APP_START[@]}") \
    >> "$WORK/app.log" 2>&1 &
  PIDS+=($!)
  for _ in $(seq 1 100); do
    curl -s -o /dev/null "http://127.0.0.1:$port/health" && return 0
    sleep 0.1
  done
  fail "the app did not start: $(tail -5 "$WORK/app.log")"
}

# login PORT: registers a new user and prints a token.
login() {
  local body
  body="$(printf '{"email":"bugs-%s@example.test","password":"bugs-password-1"}' "$RANDOM$RANDOM")"
  curl -s -o /dev/null -H 'Content-Type: application/json' --data "$body" "http://127.0.0.1:$1/register"
  curl -s -H 'Content-Type: application/json' --data "$body" "http://127.0.0.1:$1/login" | jq -r .token
}

# post PORT PATH BODY [TOKEN]: prints "STATUS BODY".
post() {
  local args=(-s -w '\n%{http_code}' -H 'Content-Type: application/json' --data "$3")
  [ -n "${4:-}" ] && args+=(-H "Authorization: Bearer $4")
  local out
  out="$(curl "${args[@]}" "http://127.0.0.1:$1$2")"
  echo "$(tail -n1 <<<"$out") $(sed '$d' <<<"$out")"
}

# captures ROUTE LABEL SINCE_MS: the IDs, oldest first.
captures() {
  (cd "$DIR" && "$REPROIT" list --json) |
    jq -r --arg r "$1" --arg l "$2" --argjson t "$3" \
      '[.[] | select(.route == $r and .label == $l and .captured_at_ms >= $t)]
       | sort_by(.captured_at_ms) | .[].id'
}

verdict() { (cd "$DIR" && "$REPROIT" check --json "$1" | jq -r '.[0].verdict') || true; }

trap cleanup EXIT
cd "$ROOT"
cargo build -q -p reproit-cli
build_app
seal_config "$DIR/reproit.toml"
cp "$DIR/reproit.toml" "$WORK/reproit.toml"
"$EXAMPLES/services/dev" >/dev/null
eval "$("$EXAMPLES/services/dev" env)"
for _ in $(seq 1 50); do
  status="$(curl -s -o /dev/null -w "%{http_code}" --aws-sigv4 "aws:amz:$AWS_REGION:s3" \
    --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" -X PUT "$S3_ENDPOINT/captures")"
  [ "$status" = 200 ] || [ "$status" = 409 ] && break
  sleep 0.2
done
ROUTE_IMPORT="POST /todos/import"
ROUTE_COUPON="POST /coupons/apply"

# --- 1. An error log is a failure ---------------------------------------------
T1="$(now_ms)"
start "$PORT"
TOKEN="$(login "$PORT")"
got="$(post "$PORT" /todos/import '{"titles":["write the report","   "]}' "$TOKEN")"
[ "${got%% *}" = 200 ] || fail "import: want 200, got $got"
sleep 2
stop_all
LOGGED="$(captures "$ROUTE_IMPORT" failure "$T1" | head -1)"
[ -n "$LOGGED" ] || fail "the logged import error gave no failure capture"
error="$(cd "$DIR" && "$REPROIT" list --json | jq -r --arg id "$LOGGED" '.[] | select(.id == $id) | .error')"
[[ "$error" == error_log* ]] || fail "$LOGGED is not an error log failure: $error"
[ "$(verdict "$LOGGED")" = still_fails ] || fail "$LOGGED does not replay as still_fails"
pass "a caught and logged error ($got) is failure $LOGGED ($error), and replays as still_fails"

T1B="$(now_ms)"
{ cat "$WORK/reproit.toml"; printf '\n[capture]\nerror_logs = false\n'; } > "$DIR/reproit.toml"
start "$PORT"
TOKEN="$(login "$PORT")"
got="$(post "$PORT" /todos/import '{"titles":["write the report","   "]}' "$TOKEN")"
sleep 2
stop_all
cp "$WORK/reproit.toml" "$DIR/reproit.toml"
[ "${got%% *}" = 200 ] || fail "import with error_logs off: want 200, got $got"
[ -z "$(captures "$ROUTE_IMPORT" failure "$T1B")" ] || fail "error_logs = false still gave a failure"
pass "with [capture] error_logs = false the same request gives no failure"

# --- 2. Success upload by new path --------------------------------------------
T2="$(now_ms)"
start "$PORT"
TOKEN="$(login "$PORT")"
for _ in 1 2 3; do curl -s -o /dev/null "http://127.0.0.1:$PORT/health"; done
for titles in '["a1"]' '["a2"]' '["b1","b2"]' '["c1","c2","c3"]'; do
  got="$(post "$PORT" /todos/import "{\"titles\":$titles}" "$TOKEN")"
  [ "${got%% *}" = 200 ] || fail "import $titles: $got"
done
sleep 2
HEALTH="$(captures "GET /health" success "$T2" | wc -l | tr -d ' ')"
IMPORTS="$(captures "$ROUTE_IMPORT" success "$T2" | wc -l | tr -d ' ')"
[ "$HEALTH" = 1 ] || fail "3 identical health checks uploaded $HEALTH successes"
[ "$IMPORTS" = 2 ] || fail "imports of 1, 1, 2, and 3 titles uploaded $IMPORTS, want 2"
pass "3 identical successes uploaded 1; imports with paths 1, 1, 2, 3 uploaded 2 (new paths, budget 2 per interval)"

# --- 3. Bug D and reproit diff ------------------------------------------------
coupon() { # PORT CODE N
  post "$1" /coupons/apply "$(printf '{"code":"%s","amount":100,"email":"buyer-%s@mailbox.org"}' "$2" "$3")"
}
[ "$(coupon "$PORT" SAVE10 1 | cut -d' ' -f1)" = 200 ] || fail "coupon SAVE10"
[ "$(coupon "$PORT" SAVE20 2 | cut -d' ' -f1)" = 200 ] || fail "coupon SAVE20"
[ "$(coupon "$PORT" LEGACY 3 | cut -d' ' -f1)" = 500 ] || fail "coupon LEGACY: bug D"
stop_all
# A new process: the failure rate limit is per process and error identity.
start "$PORT"
[ "$(coupon "$PORT" SPRING 4 | cut -d' ' -f1)" = 500 ] || fail "coupon SPRING: bug D"
sleep 2
stop_all
FAILS="$(captures "$ROUTE_COUPON" failure "$T2")"
[ "$(wc -l <<<"$FAILS" | tr -d ' ')" = 2 ] || fail "bug D gave failures: $FAILS"
FIRST="$(head -1 <<<"$FAILS")"
IDENTITY="$(cd "$DIR" && "$REPROIT" list --json | jq -r --arg id "$FIRST" '.[] | select(.id == $id) | .identity')"
(cd "$DIR" && "$REPROIT" diff --json "$FIRST") > "$WORK/diff-one.json"
(cd "$DIR" && "$REPROIT" diff --json "$IDENTITY") > "$WORK/diff-identity.json"
(cd "$DIR" && "$REPROIT" diff "$IDENTITY") > "$WORK/diff-identity.txt"
jq -e '[.differences[].field | select(test("discount"))] | length > 0' "$WORK/diff-one.json" >/dev/null ||
  fail "diff $FIRST does not name discount: $(cat "$WORK/diff-one.json")"
first="$(jq -r '.differences[0].field' "$WORK/diff-identity.json")"
[[ "$first" == *discount* ]] || fail "diff $IDENTITY ranks $first first, not discount"
jq -e '.differences[] | select(.field | test("email")) | select(.failure == "<redacted>")' \
  "$WORK/diff-one.json" >/dev/null || fail "the redacted email is not shown as different"
grep -q "mailbox.org" "$WORK"/diff-* && fail "a diff shows a redacted email"
pass "diff $FIRST names discount; diff $IDENTITY ranks '$first' first; the email shows only as <redacted>"
pass "identity diff output: $(sed -n 3p "$WORK/diff-identity.txt" | cut -c1-110)"

# --- 4. reproit want, on each sink kind ---------------------------------------
GCS=http://gcs.reproit.localhost
AZURE=http://azure.reproit.localhost/devstoreaccount1
AZURITE_KEY="Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw=="
export STORAGE_EMULATOR_HOST="$GCS" AZURE_STORAGE_KEY="$AZURITE_KEY"
"$EXAMPLES/sinks-test.sh" buckets

mcp_get() { # ID: the capture, through the MCP get tool
  printf '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get","arguments":{"id":"%s"}}}\n' "$1" |
    (cd "$DIR" && "$REPROIT" mcp) | jq -r '.result.content[0].text'
}

want_on() { # KIND URL ENDPOINT
  {
    sed '/^\[sink\]/,$d' "$WORK/reproit.toml"
    printf '[sink]\nkind = "%s"\nurl = "%s"\n' "$1" "$2"
    printf 'public_key = "%s"\n' "$PUBLIC_KEY"
    [ -n "$3" ] && printf 'endpoint = "%s"\n' "$3"
    printf '\n'
    sed -n '/^\[compare\]/,$p' "$WORK/reproit.toml"
  } > "$DIR/reproit.toml"
  local a=$((PORT + 1)) b=$((PORT + 2)) id="want-$1-$RANDOM$RANDOM"
  start "$a" REPROIT_JOURNAL_DIR="$WORK/journal-$1-a" REPROIT_WANTED_INTERVAL_MS=1000
  start "$b" REPROIT_JOURNAL_DIR="$WORK/journal-$1-b" REPROIT_WANTED_INTERVAL_MS=1000
  # The first health check is a new path and uploads. The wanted one does not.
  curl -s -o /dev/null "http://127.0.0.1:$a/health"
  curl -s -o /dev/null -H "x-request-id: $id" "http://127.0.0.1:$a/health"
  for _ in 1 2 3 4 5; do
    curl -s -o /dev/null "http://127.0.0.1:$a/health"
    curl -s -o /dev/null "http://127.0.0.1:$b/health"
  done
  sleep 1
  local found
  found="$(cd "$DIR" && "$REPROIT" want --json --wait 30 "$id" | jq -r '.capture // empty')"
  [ -n "$found" ] || fail "$1: want $id gave no capture"
  local capture
  capture="$(mcp_get "$found")"
  [ "$(jq -r .request_id <<<"$capture")" = "$id" ] || fail "$1: $found is not request $id"
  [ "$(jq -r .wanted <<<"$capture")" = true ] || fail "$1: $found is not marked wanted"
  local replayed
  replayed="$(verdict "$found")"
  [ "$replayed" = same ] || fail "$1: $found replays as $replayed"
  local started=$SECONDS out code=0
  local wait=10
  out="$(cd "$DIR" && "$REPROIT" want --wait "$wait" "gone-$id")" || code=$?
  local waited=$((SECONDS - started))
  stop_all
  [ "$code" = 1 ] && [[ "$out" == "no instance had request gone-$id"* ]] ||
    fail "$1: an unknown request gave code $code: $out"
  [ "$waited" -le $((wait + 3)) ] || fail "$1: the unknown request took $waited s"
  (cd "$DIR" && "$REPROIT" prune >/dev/null)
  pass "$1: want $id gave $found from instance A of 2 (replays: $replayed); an unknown ID gave 'no instance had it' in $waited s"
}

want_on s3 "s3://captures/want-$RANDOM" "$S3_ENDPOINT"
want_on gcs "gs://captures/want-$RANDOM" "$GCS"
want_on azure "azure://devstoreaccount1/captures/want-$RANDOM" "$AZURE"
want_on dir "$WORK/dir-sink" ""
echo "finding bugs: all checks passed for $APP"
