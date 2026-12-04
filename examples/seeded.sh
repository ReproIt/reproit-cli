#!/usr/bin/env bash
# The acceptance test of seeded replay: a race and a stale cache, each caught
# by an assertion, and each fix proved against a real temporary database.
#
#   examples/seeded.sh todo-axum [MODE]
#   examples/seeded.sh todo-express [MODE]
#
# MODE selects the servers that check starts for seeded replay:
#   containers  Docker or Podman (the default)
#   local       the [seeded] postgres and redis binaries. The check runs with
#               a docker and a podman on PATH that always fail, and with a copy
#               of reproit.toml that names the binaries. SEEDED_POSTGRES_BIN
#               (default: pg_config --bindir) and SEEDED_REDIS_SERVER (default:
#               redis-server on PATH) override them.
#   both        containers, then local
#   record      record the two captures and stop, with no check
#
# 1. Record against live services: GET /items, GET /summary (a miss), then
#    two orders at once for one item with stock 1, item after item, until
#    one order makes the stock negative (bug E). Then GET /summary is a
#    stale hit (bug F). Both are assertion captures.
# 2. Strict replay of the race gives still_fails: the recording has the
#    negative stock.
# 3. check --seeded gives still_fails (seeded) for both captures.
# 4. The BUG E edit (an atomic update): the race is fixed (seeded). Strict
#    replay diverges at the changed update, so check goes to seeded replay
#    by itself. The stale summary still fails.
# 5. The BUG F edit (delete the summary after an order): the stale summary is
#    fixed (seeded).
# 6. The INCOMPLETE edit (the order also reads a coupon, which no capture
#    read): the race is incomplete.
# Every edit is reverted at the end, also on failure.
set -euo pipefail

APP="${1:?usage: seeded.sh todo-axum|todo-express [containers|local|both|record]}"
MODE="${2:-containers}"
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
DIR="$EXAMPLES/$APP"
REPROIT="$ROOT/target/debug/reproit"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-seeded.XXXXXX")"
PORT="${PORT:-18490}"
# The app inserts 20 items with stock 1, and each race attempt uses a fresh
# one. 20 attempts of 2 orders also keep GET /items and the first GET
# /summary inside the prefix ring of 64 operations.
ITEMS=20
FAILURES=0

case "$MODE" in
  containers | local | both | record) ;;
  *) echo "unknown mode $MODE" >&2; exit 2 ;;
esac

# shellcheck source=/dev/null
source "$DIR/acceptance-app.sh"
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }
# A failed check step is reported, and the next steps still run.
fail_step() { echo "FAIL $*" >&2; FAILURES=$((FAILURES + 1)); }
now_ms() { echo $(($(date +%s) * 1000)); }

cleanup() {
  stop_app
  if [ -d "$WORK/src" ]; then
    rm -rf "${DIR:?}/src"
    cp -R "$WORK/src" "$DIR/src"
  fi
  [ -f "$WORK/reproit.toml" ] && cp "$WORK/reproit.toml" "$DIR/reproit.toml"
  restore_configs
  rm -rf "${WORK:?}"
}
trap cleanup EXIT

# call METHOD PATH [BODY]: prints "STATUS BODY", with the token.
call() {
  local args=(-s -w '\n%{http_code}' -X "$1" -H "Authorization: Bearer $TOKEN")
  [ -n "${3:-}" ] && args+=(-H 'Content-Type: application/json' --data "$3")
  local out
  out="$(curl "${args[@]}" "http://127.0.0.1:$PORT$2")"
  echo "$(tail -n1 <<<"$out") $(sed '$d' <<<"$out")"
}

# race ITEM: two orders of one unit at the same time, from one curl process
# so that they leave within a millisecond of each other. Prints the lowest
# stock that an order returned.
race() {
  local body="{\"item_id\":$1,\"quantity\":1}" args=() n
  for n in 1 2; do
    [ "$n" = 2 ] && args+=(--next)
    rm -f "$WORK/order-$n.json"
    args+=(-s -o "$WORK/order-$n.json" -H "Authorization: Bearer $TOKEN"
      -H 'Content-Type: application/json' --data "$body" "http://127.0.0.1:$PORT/orders")
  done
  curl -Z --parallel-immediate "${args[@]}"
  jq -s '[.[].stock | numbers] | min // 0' "$WORK/order-1.json" "$WORK/order-2.json"
}

# capture ROUTE MESSAGE: the newest failure of the route since T0 whose
# error holds MESSAGE.
capture() {
  (cd "$DIR" && "$REPROIT" bugs --captures --json) |
    jq -r --arg r "$1" --arg m "$2" --argjson t "$T0" \
      '[.[] | select(.route == $r and .label == "failure" and .captured_at_ms >= $t
        and ((.error // "") | contains($m)))] | sort_by(.captured_at_ms) | last | .id // empty'
}

# expect STEP ID VERDICT SEEDED [CHECK FLAGS...]: one check, one PASS or FAIL.
expect() {
  local step="$1" id="$2" verdict="$3" seeded="$4"
  shift 4
  local out got
  out="$(cd "$DIR" && "$REPROIT" check --json "$@" "$id" 2>"$WORK/check.err")" || true
  got="$(jq -r '.[0] | "\(.verdict) seeded=\(.seeded)"' <<<"$out" 2>/dev/null)" || got=""
  if [ "$got" = "$verdict seeded=$seeded" ]; then
    pass "$step: $id is $got"
  else
    local detail
    detail="$(jq -r '.[0].detail // empty' <<<"$out" 2>/dev/null | cut -c1-160)" || detail=""
    fail_step "$step: $id: want $verdict seeded=$seeded, got '${got:-no result}' $detail $(tail -3 "$WORK/check.err")"
  fi
}

# keep_fixed ID: keep decides with seeded replay too, so a fix that changes a
# database or cache call can become a kept check (step 12 trial). The kept
# file is removed again: the script leaves no new kept check.
keep_fixed() {
  local kept="$DIR/reproit/kept/$1.json" out
  out="$(cd "$DIR" && "$REPROIT" keep --json "$1" 2>&1)" || true
  if [ -f "$kept" ] && jq -e '.expected.status < 500' "$kept" >/dev/null; then
    expect "the kept check of the fix" "$1" fixed true
  else
    fail_step "keep of the fixed $1: $(tail -2 <<<"$out")"
  fi
  rm -f "${kept:?}"
}

# use_servers containers|local: the servers that the next checks start.
use_servers() {
  cp "$WORK/reproit.toml" "$DIR/reproit.toml"
  CHECK_PATH="$PATH"
  [ "$1" = local ] || return 0
  local postgres="${SEEDED_POSTGRES_BIN:-$(pg_config --bindir 2>/dev/null || true)}"
  local redis="${SEEDED_REDIS_SERVER:-$(command -v redis-server || true)}"
  [ -x "$postgres/initdb" ] && [ -x "$postgres/postgres" ] && [ -x "$postgres/pg_ctl" ] &&
    [ -x "$postgres/psql" ] ||
    fail "local mode needs initdb, postgres, pg_ctl, and psql in '$postgres' (set SEEDED_POSTGRES_BIN)"
  [ -x "$redis" ] || fail "local mode needs redis-server (set SEEDED_REDIS_SERVER)"
  mkdir -p "$WORK/no-containers"
  for tool in docker podman; do
    printf '#!/bin/sh\nexit 1\n' > "$WORK/no-containers/$tool"
    chmod +x "$WORK/no-containers/$tool"
  done
  CHECK_PATH="$WORK/no-containers:$PATH"
  printf '\n[seeded]\npostgres = "%s"\nredis = "%s"\n' "$postgres" "$redis" >> "$DIR/reproit.toml"
}

# checks containers|local: steps 2 to 6 with these servers.
checks() {
  echo "--- seeded replay with $1 servers"
  use_servers "$1"
  local saved="$PATH"
  PATH="$CHECK_PATH"
  expect "strict replay of the race" "$RACE" still_fails false
  expect "seeded race before the fix" "$RACE" still_fails true --seeded
  expect "seeded stale summary before the fix" "$STALE" still_fails true --seeded
  (cd "$DIR" && fix_e) || fail_step "the BUG E edit did not apply"
  expect "race after the BUG E edit" "$RACE" fixed true
  expect "stale summary after the BUG E edit" "$STALE" still_fails true
  (cd "$DIR" && fix_f) || fail_step "the BUG F edit did not apply"
  expect "stale summary after the BUG F edit" "$STALE" fixed true
  keep_fixed "$STALE"
  (cd "$DIR" && incomplete_read) || fail_step "the INCOMPLETE edit did not apply"
  expect "race with a read of an unseeded row" "$RACE" incomplete true
  (cd "$DIR" && restore_source)
  PATH="$saved"
}

cd "$ROOT"
cargo build -q -p reproit-cli
build_app
cp -R "$DIR/src" "$WORK/src"
seal_config "$DIR/reproit.toml"
cp "$DIR/reproit.toml" "$WORK/reproit.toml"

# --- 1. Record ----------------------------------------------------------------
"$EXAMPLES/services/dev" >/dev/null
eval "$("$EXAMPLES/services/dev" env)"
# The proxy answers 502 until it routes to a new MinIO, so retry.
for _ in $(seq 1 50); do
  status="$(curl -s -o /dev/null -w "%{http_code}" --aws-sigv4 "aws:amz:$AWS_REGION:s3" \
    --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" -X PUT "$S3_ENDPOINT/captures")"
  [ "$status" = 200 ] || [ "$status" = 409 ] && break
  sleep 0.2
done
# Fresh items and no cached summary: the startup inserts the items again.
"$EXAMPLES/services/dev" exec -T postgres psql -U todo -d todo -q \
  -c 'SET client_min_messages = warning; DROP TABLE IF EXISTS items'
"$EXAMPLES/services/dev" exec -T redis redis-cli DEL summary >/dev/null

# A capture holds the earlier operations of its process. The login reads a
# user by email, and seeded replay cannot know that this read is complete
# (decision 96). So the user logs in from another process first, as a real
# user logs in long before an order.
cd "$DIR"
start_app record "$PORT"
CREDENTIALS="$(printf '{"email":"seeded-%s@example.test","password":"seeded-password-1"}' "$RANDOM$RANDOM")"
curl -s -o /dev/null -H 'Content-Type: application/json' --data "$CREDENTIALS" \
  "http://127.0.0.1:$PORT/register"
TOKEN="$(curl -s -H 'Content-Type: application/json' --data "$CREDENTIALS" \
  "http://127.0.0.1:$PORT/login" | jq -r .token)"
stop_app
[ -n "$TOKEN" ] && [ "$TOKEN" != null ] || fail "the login gave no token"

T0="$(now_ms)"
start_app record "$PORT"
got="$(call GET /items)"
[ "${got%% *}" = 200 ] || fail "GET /items: $got"
fresh="$(jq '[.[] | select(.stock == 1)] | length' <<<"${got#* }")"
[ "$fresh" = "$ITEMS" ] || fail "GET /items: want $ITEMS items with stock 1, got $fresh"
got="$(call GET /summary)"
[ "$got" = "200 {\"total_stock\":$ITEMS}" ] || fail "GET /summary (a miss): $got"
pass "GET /items gave $ITEMS items with stock 1, GET /summary cached total_stock $ITEMS"

ATTEMPTS=0
for item in $(seq 1 "$ITEMS"); do
  if [ "$(race "$item")" -lt 0 ]; then
    ATTEMPTS="$item"
    break
  fi
done
[ "$ATTEMPTS" != 0 ] || fail "no race in $ITEMS attempts: two orders never overlapped"
pass "two orders at once made the stock of item $ATTEMPTS negative (attempt $ATTEMPTS of $ITEMS)"

got="$(call GET /summary)"
[ "$got" = "200 {\"total_stock\":$ITEMS}" ] || fail "GET /summary (a stale hit): $got"
sleep 2
stop_app

RACE="$(capture "POST /orders" "stock went negative")"
STALE="$(capture "GET /summary" "summary is stale")"
[ -n "$RACE" ] || fail "the race gave no capture with 'stock went negative'"
[ -n "$STALE" ] || fail "the stale summary gave no capture with 'summary is stale'"
pass "captured the race ($RACE) and the stale summary ($STALE)"
[ "$MODE" = record ] && { echo "seeded: record passed for $APP"; exit 0; }

# --- 2 to 6. Check --------------------------------------------------------------
case "$MODE" in
  containers | local) checks "$MODE" ;;
  both) checks containers; checks local ;;
esac
[ "$FAILURES" = 0 ] || fail "$FAILURES seeded check steps failed for $APP"
echo "seeded: all checks passed for $APP ($MODE)"
