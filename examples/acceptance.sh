#!/usr/bin/env bash
# The acceptance test of Repro It: the full flow from a request to a kept
# check, against one example app. Read it top to bottom to see the product.
#
#   examples/acceptance.sh todo-axum
#   examples/acceptance.sh todo-express
#
# 1. Record against live services (Postgres, Redis, MinIO, Mailpit). The SDK
#    uploads captures to the S3 sink in MinIO.
# 2. Each uploaded capture is sealed to the key that `reproit init` made,
#    and the opened capture holds no secret. `reproit bugs` without the
#    private key fails.
# 3. An injected SDK fault never changes an app response.
# 4. Keep the three planted failures and one success per route. keep shrinks
#    each one. Redaction masks an email by its shape, and keep refuses a
#    capture with a value that looks like a key.
# 5. Stop every service. Replay works with no database, network, or secrets:
#    still_fails before each fix, fixed after it, same for successes.
# 6. A behavior change is changed until kept. A new call that is not a
#    database or cache call is diverged. (A new database or cache call goes
#    to seeded replay: see examples/seeded.sh.) An API rename is stale until
#    ported.
#
# The kept checks stay in examples/<app>/reproit/kept/ for replay on other
# hosts: `reproit check` there gives still_fails for the failures and same
# for the successes.
set -euo pipefail

APP="${1:?usage: acceptance.sh todo-axum|todo-express}"
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
DIR="$EXAMPLES/$APP"
REPROIT="$ROOT/target/debug/reproit"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-acceptance.XXXXXX")"
PORT="${PORT:-18190}"

# shellcheck source=/dev/null
source "$DIR/acceptance-app.sh"
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }

cleanup() {
  stop_app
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
seal_config "$DIR/reproit.toml"
cp -R "$DIR/src" "$WORK/src"
cd "$DIR"

# --- 1. Record against live services -----------------------------------------
"$EXAMPLES/services/dev" >/dev/null
eval "$("$EXAMPLES/services/dev" env)"
# The proxy answers 502 until it routes to a new MinIO, so retry.
for _ in $(seq 1 50); do
  status="$(curl -s -o /dev/null -w "%{http_code}" --aws-sigv4 "aws:amz:$AWS_REGION:s3" \
    --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" -X PUT "$S3_ENDPOINT/captures")"
  [ "$status" = 200 ] || [ "$status" = 409 ] && break
  sleep 0.2
done
rm -rf reproit/kept .reproit
build_app

export EMAIL="acceptance-$RANDOM@example.test" PASSWORD="acceptance-password-1"
LEAK_ADDRESS="alice.leak@mailbox.org"
# A test-mode API token made for this run: redaction masks no such shape, so
# only the keep scan can stop it.
LEAK_KEY="sk_test_$(openssl rand -hex 12)"
start_app record "$PORT"
BUG_A_STATUS=500 BUG_C_STATUS=500 /bin/bash "$EXAMPLES/smoke.sh" "http://127.0.0.1:$PORT" >/dev/null
sleep 2
stop_app
# A process uploads each success path once, so the request with the leak
# runs in a new process, where its path is new again.
start_app record "$PORT"
TOKEN="$(curl -s -H 'Content-Type: application/json' \
  --data "$(printf '{"email":"%s","password":"%s"}' "$EMAIL" "$PASSWORD")" \
  "http://127.0.0.1:$PORT/login" | jq -r .token)"
curl -s -o /dev/null -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  --data "{\"title\":\"write to $LEAK_ADDRESS with key $LEAK_KEY\"}" "http://127.0.0.1:$PORT/todos"
sleep 2
stop_app
"$REPROIT" bugs --captures --json > "$WORK/list.json"
pass "recorded $(jq length "$WORK/list.json") captures in the S3 sink"

capture_id() { # route status label [nth]
  jq -r --arg r "$1" --argjson s "$2" --arg l "$3" --argjson n "${4:-0}" \
    '[.[] | select(.route == $r and .status == $s and .label == $l)] | sort_by(.captured_at_ms) | .[$n].id // empty' \
    "$WORK/list.json"
}
FAIL_A="$(capture_id "GET $ROUTE_DOWNLOAD" 500 failure)"
FAIL_B="$(capture_id "GET /stats" 200 failure)"
FAIL_C="$(capture_id "POST /todos/undo-archive" 500 failure)"
[ -n "$FAIL_A" ] && [ -n "$FAIL_B" ] && [ -n "$FAIL_C" ] || fail "a planted failure was not captured"
pass "captured bug A ($FAIL_A), bug B assertion ($FAIL_B), bug C ($FAIL_C)"

# --- 2. Sealed uploads, and no secret in an opened capture --------------------
# The raw object is ciphertext, so the secrets are looked for in the capture
# that the CLI opens with the private key (the MCP get tool).
mkdir -p "$WORK/uploaded" "$WORK/opened"
jq -r '.[].id' "$WORK/list.json" | while read -r id; do
  curl -s --aws-sigv4 "aws:amz:$AWS_REGION:s3" --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" \
    "$S3_ENDPOINT/captures/$APP/$RUN_PREFIX/captures/$id.json" > "$WORK/uploaded/$id.json"
  [ "$(head -c 21 "$WORK/uploaded/$id.json")" = "age-encryption.org/v1" ] ||
    fail "the uploaded capture $id is not sealed: $(head -c 80 "$WORK/uploaded/$id.json")"
  printf '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get","arguments":{"id":"%s"}}}\n' \
    "$id" | "$REPROIT" mcp | jq -r '.result | select(.isError == false) | .content[0].text' \
    > "$WORK/opened/$id.json"
  jq -e --arg id "$id" '.id == $id' "$WORK/opened/$id.json" >/dev/null || fail "cannot open $id"
done
for secret in "$EMAIL" "$PASSWORD" "$JWT_SECRET" "$S3_SECRET_KEY" "todo-dev-password" "eyJ"; do
  if grep -rlF -- "$secret" "$WORK/opened" >/dev/null; then
    fail "an uploaded capture holds a secret: $secret"
  fi
done
pass "the $(ls "$WORK/uploaded" | wc -l | tr -d ' ') uploaded captures are sealed, and no redacted value appears in them when opened"
if env -u REPROIT_PRIVATE_KEY "$REPROIT" bugs > "$WORK/no-key.txt" 2>&1; then
  fail "reproit bugs without REPROIT_PRIVATE_KEY read the sealed captures"
fi
grep -q REPROIT_PRIVATE_KEY "$WORK/no-key.txt" || fail "reproit bugs without the key: $(cat "$WORK/no-key.txt")"
pass "reproit bugs without the private key fails: $(head -1 "$WORK/no-key.txt" | cut -c1-90)"

# --- 3. An SDK fault never changes an app response -----------------------------
for fault in begin effect end sink; do
  REPROIT_FAULT="$fault" start_app record "$PORT"
  BUG_A_STATUS=500 BUG_C_STATUS=500 EMAIL="fault-$fault-$RANDOM@example.test" \
    /bin/bash "$EXAMPLES/smoke.sh" "http://127.0.0.1:$PORT" >/dev/null || fail "fault $fault changed a response"
  stop_app
done
pass "injected faults (begin, effect, end, sink) left every smoke response unchanged"

# --- 4. Keep checks -----------------------------------------------------------
"$REPROIT" keep "$FAIL_A" "$FAIL_B" "$FAIL_C" >/dev/null
PREFIX_BEFORE="$(jq '.prefix | length' "$WORK/opened/$FAIL_C.json")"
PREFIX_AFTER="$(jq '.prefix | length' "reproit/kept/$FAIL_C.json")"
[ "$PREFIX_AFTER" -lt "$PREFIX_BEFORE" ] || fail "bug C did not shrink ($PREFIX_BEFORE operations)"
pass "kept the 3 failures; bug C shrank from $PREFIX_BEFORE to $PREFIX_AFTER prefix operations"

SUCCESSES=""
for route in "GET /todos:200" "GET /stats:200" "PATCH $ROUTE_TODO:200" "POST /login:200" \
             "POST /register:201" "GET /health:200" "todo_created:200"; do
  id="$(capture_id "${route%:*}" "${route##*:}" success)"
  [ -n "$id" ] || fail "no success capture for $route"
  SUCCESSES="$SUCCESSES $id"
done
LIST_TODOS="$(capture_id "GET /todos" 200 success)"
# shellcheck disable=SC2086
"$REPROIT" keep --no-build $SUCCESSES >/dev/null
pass "kept one success per route:$SUCCESSES"

LEAK="$(capture_id "POST /todos" 201 success 1)"
grep -qF "$LEAK_ADDRESS" "$WORK/opened/$LEAK.json" && fail "$LEAK holds the email $LEAK_ADDRESS"
grep -qF "$LEAK_KEY" "$WORK/opened/$LEAK.json" || fail "$LEAK does not hold the key-shaped value"
if "$REPROIT" keep --no-build "$LEAK" > "$WORK/leak.txt" 2>&1; then
  fail "keep accepted a capture with the key-shaped value $LEAK_KEY"
fi
grep -q "API token" "$WORK/leak.txt" || fail "keep refused $LEAK for another reason: $(cat "$WORK/leak.txt")"
grep -rqF "$LEAK_KEY" reproit/kept && fail "a kept check holds $LEAK_KEY"
pass "redaction masked the email in $LEAK by its shape, and keep refused its key-shaped value"
cp -R reproit/kept "$WORK/kept"

# --- 5. Offline: no database, network, or secrets ------------------------------
# SHARED_SERVICES=1 leaves a stack that other runs use. Replay still gets no
# service address or secret, and its sandbox blocks the network.
[ -n "${SHARED_SERVICES:-}" ] || "$EXAMPLES/services/dev" down >/dev/null 2>&1
unset DATABASE_URL REDIS_URL S3_ENDPOINT S3_BUCKET S3_ACCESS_KEY S3_SECRET_KEY MAIL_URL JWT_SECRET \
  AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY
if [ -n "${SHARED_SERVICES:-}" ]; then
  pass "unset every service address and secret (the shared stack stays up)"
else
  pass "stopped every service and removed their network"
fi

verdicts() { # prints "id verdict" lines; the exit code is check's
  "$REPROIT" check --json "$@" > "$WORK/check.json" || true
  jq -r '.[] | "\(.id) \(.verdict)"' "$WORK/check.json"
}
expect() { # id verdict
  grep -q "^$1 $2\$" "$WORK/verdicts" || fail "$1: want $2, got $(grep "^$1 " "$WORK/verdicts")"
}

verdicts > "$WORK/verdicts"
for id in $FAIL_A $FAIL_B $FAIL_C; do expect "$id" still_fails; done
for id in $SUCCESSES; do expect "$id" same; done
pass "before the fixes: 3 still_fails, $(echo $SUCCESSES | wc -w | tr -d ' ') same"

fix_a; fix_b; fix_c
verdicts > "$WORK/verdicts"
for id in $FAIL_A $FAIL_B $FAIL_C; do expect "$id" fixed; done
for id in $SUCCESSES; do expect "$id" same; done
# Kept checks are plain files, so CI checks them with no private key.
env -u REPROIT_PRIVATE_KEY "$REPROIT" check --no-build >/dev/null || fail "check failed after the fixes"
pass "after the fixes: 3 fixed, every success same, check exits 0 with no private key"

# --- 6. Behavior change, new call, API rename ---------------------------------
change_behavior
verdicts "$LIST_TODOS" > "$WORK/verdicts"
expect "$LIST_TODOS" changed
"$REPROIT" check --no-build "$LIST_TODOS" >/dev/null && fail "check passed with a changed success"
"$REPROIT" keep --no-build "$LIST_TODOS" >/dev/null
verdicts "$LIST_TODOS" > "$WORK/verdicts"
expect "$LIST_TODOS" same
pass "a behavior change is changed until kept, then same"
restore_source

add_call
verdicts "$LIST_TODOS" > "$WORK/verdicts"
expect "$LIST_TODOS" diverged
pass "a new random call is diverged: $(jq -r '.[0].detail' "$WORK/check.json" | cut -c1-80)"
restore_source

rename_route
rm -rf reproit/kept && cp -R "$WORK/kept" reproit/kept
verdicts "$LIST_TODOS" > "$WORK/verdicts"
expect "$LIST_TODOS" stale
"$REPROIT" check --no-build "$LIST_TODOS" >/dev/null || fail "a stale check failed the run"
"$REPROIT" keep --no-build "$LIST_TODOS" --route /todos=/tasks >/dev/null
verdicts "$LIST_TODOS" > "$WORK/verdicts"
expect "$LIST_TODOS" same
jq -e '.ported.changes | length > 0' "reproit/kept/$LIST_TODOS.json" >/dev/null || fail "the port stored no diff"
pass "an API rename is stale (a warning), and reproit keep --route makes it same with a stored diff"
restore_source

# Leave the kept checks as they were before the fixes, for other hosts.
rm -rf reproit/kept && cp -R "$WORK/kept" reproit/kept
"$REPROIT" check --no-build --json > /dev/null || true
echo "acceptance: all checks passed for $APP"
