#!/usr/bin/env bash
# Drive every route of a running example app against live services and check
# the planted bugs. Usage: examples/smoke.sh http://127.0.0.1:8080
set -euo pipefail
BASE="${1:?usage: smoke.sh BASE_URL}"
EMAIL="${EMAIL:-smoke-$RANDOM$RANDOM@example.test}"
PASSWORD="${PASSWORD:-correct-horse-battery}"
# Bodies are built outside command substitutions: bash 3.2 (macOS) mis-parses
# escaped quotes inside "$(...)".
CREDENTIALS="$(printf '{"email":"%s","password":"%s"}' "$EMAIL" "$PASSWORD")"
WRONG_PASSWORD="$(printf '{"email":"%s","password":"wrong-password"}' "$EMAIL")"

fail() { echo "smoke: $*" >&2; exit 1; }

# request METHOD PATH [BODY] [extra curl args...]: prints "STATUS BODY".
request() {
  local method="$1" path="$2" body="${3:-}"
  shift 3 || shift $#
  local args=(-s -X "$method" -w '\n%{http_code}' "$BASE$path")
  [ -n "${TOKEN:-}" ] && args+=(-H "Authorization: Bearer $TOKEN")
  [ -n "$body" ] && args+=(-H 'Content-Type: application/json' --data "$body")
  local out
  out="$(curl "${args[@]}" "$@")"
  echo "$(tail -n1 <<<"$out") $(sed '$d' <<<"$out")"
}

expect() {
  local want="$1" got="$2" what="$3"
  [ "${got%% *}" = "$want" ] || fail "$what: want $want, got $got"
  echo "ok  $what -> $got" | cut -c1-120
}

expect 200 "$(request GET /health)" "health"
expect 400 "$(request POST /register '{"email":"bad","password":"x"}')" "register validation"
expect 201 "$(request POST /register "$CREDENTIALS")" "register"
expect 409 "$(request POST /register "$CREDENTIALS")" "duplicate"
expect 401 "$(request POST /login "$WRONG_PASSWORD")" "bad login"
login="$(request POST /login "$CREDENTIALS")"
expect 200 "$login" "login"
TOKEN="$(jq -r .token <<<"${login#* }")"

expect 401 "$(TOKEN=bad request GET /todos)" "bad token"
expect 400 "$(request POST /todos '{"title":""}')" "empty title"
created="$(request POST /todos '{"title":"buy milk"}')"
expect 201 "$created" "create todo"
TODO="$(jq -r .id <<<"${created#* }")"
expect 200 "$(request GET /todos)" "list todos"
expect 200 "$(request PATCH "/todos/$TODO" '{"done":true}')" "mark done"
expect 404 "$(request PATCH /todos/999999999 '{"done":true}')" "patch missing"

upload="$(curl -s -w '\n%{http_code}' -X POST -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: text/plain' --data-binary 'hello attachment' "$BASE/todos/$TODO/attachments")"
expect 201 "$(tail -n1 <<<"$upload") $(sed '$d' <<<"$upload")" "upload typed"
TYPED="$(sed '$d' <<<"$upload" | jq -r .id)"
expect 200 "$(request GET "/todos/$TODO/attachments/$TYPED")" "download typed"

untyped="$(curl -s -w '\n%{http_code}' -X POST -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type:' --data-binary 'no type' "$BASE/todos/$TODO/attachments")"
expect 201 "$(tail -n1 <<<"$untyped") $(sed '$d' <<<"$untyped")" "upload untyped"
UNTYPED="$(sed '$d' <<<"$untyped" | jq -r .id)"
expect "${BUG_A_STATUS:-500}" "$(request GET "/todos/$TODO/attachments/$UNTYPED")" "bug A download untyped"

expect 200 "$(request GET /stats)" "stats before archive"
expect 404 "$(request POST /todos/undo-archive)" "undo with no list"
expect 200 "$(request POST "/todos/$TODO/archive")" "archive"
stats="$(request GET /stats)"
expect 200 "$stats" "bug B stats after archive"
open="$(jq -r .open <<<"${stats#* }")"
[ "$open" -lt 0 ] || [ "${BUG_B_FIXED:-0}" = 1 ] || fail "bug B: open should be negative, got $open"
expect 200 "$(request POST /todos/undo-archive)" "undo archive"
expect "${BUG_C_STATUS:-500}" "$(request POST /todos/undo-archive)" "bug C undo on empty list"
expect 204 "$(request POST /logout)" "logout"
expect 401 "$(request GET /todos)" "after logout"
echo "smoke: all checks passed"
