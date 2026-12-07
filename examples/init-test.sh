#!/usr/bin/env bash
# The init test of the Rust SDK: `reproit init` turns todo-axum without its
# Repro It edits into a recording app with no manual edits.
#
# 1. Copy examples/todo-axum outside the workspace and apply
#    without-reproit.patch: the app with raw sqlx, redis, reqwest, and tokio,
#    as a team writes it before Repro It.
# 2. `reproit init --dry-run` prints the edits and changes no file.
# 3. `reproit init --yes` makes them. Clippy with the written ban list then
#    reports nothing.
#    It writes a public key in reproit.toml, and the private key and the
#    mask key to files in the user config folder. It prints no key.
# 4. The app records a planted bug against the example services, and
#    `reproit check` gives still_fails with the key file
#    that init wrote. The coupon query decodes a tuple, and its argument
#    goes through `PgArguments` and `query_as_with`. `reproit check`
#    gives same for a success of that route, so replayed rows decode as
#    `sqlx` rows (trial 15).
#
# Usage: examples/init-test.sh   (the services stack is started or reused)
set -euo pipefail

EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
REPROIT="$ROOT/target/debug/reproit"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-init-test.XXXXXX")"
APP="$WORK/todo-axum"
PORT="${PORT:-18194}"
APP_PID=""
KEY_FILE=""

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }

cleanup() {
  if [ -n "$APP_PID" ]; then
    kill "$APP_PID" 2>/dev/null || true
    wait "$APP_PID" 2>/dev/null || true
  fi
  # The key of this test copy only. It is in the user config folder.
  if [ -n "${KEY_FILE:-}" ]; then rm -f -- "${KEY_FILE:?}"; fi
  if [ -n "${REPROIT_REDACT_KEY_FILE:-}" ]; then rm -f -- "${REPROIT_REDACT_KEY_FILE:?}"; fi
  rm -rf "${WORK:?}"
}
trap cleanup EXIT

# Every file except git's, with its hash.
tree_hash() {
  (cd "$APP" && find . -path ./.git -prune -o -type f -print | LC_ALL=C sort | xargs shasum)
}

(cd "$ROOT" && cargo build -q -p reproit-cli)

# --- 1. The app before Repro It ----------------------------------------------
mkdir -p "$APP"
printf '/target\n' > "$APP/.gitignore"
cp -R "$EXAMPLES/todo-axum/Cargo.toml" "$EXAMPLES/todo-axum/src" "$APP/"
# The workspace lock file pins the versions the workspace already built.
cp "$ROOT/Cargo.lock" "$APP/"
(cd "$APP" && patch -s -p1 < "$EXAMPLES/todo-axum/without-reproit.patch")
if grep -ril reproit "$APP/src" "$APP/Cargo.toml"; then
  fail "the plain app still names reproit"
fi
cd "$APP"
git init -q .
git add -A
git -c user.name=init-test -c user.email=init-test@example.test commit -qm "plain app"
cargo build -q
pass "the plain app builds and names no reproit"

# --- 2. --dry-run changes nothing ---------------------------------------------
before="$(tree_hash)"
"$REPROIT" init --dry-run --sdk-path "$ROOT/crates/sdk" > "$WORK/dry-run.diff"
[ "$(tree_hash)" = "$before" ] || fail "init --dry-run changed a file"
grep -q AGE-SECRET-KEY "$WORK/dry-run.diff" && fail "init --dry-run printed a private key"
for edit in "+use reproit::sqlx::PgPool;" "+use reproit::sqlx::postgres::PgArguments;" \
  "reproit::sqlx::query_as_with::<" "+    reproit::serve(listener" "+    reproit::init!();"; do
  grep -qF -- "$edit" "$WORK/dry-run.diff" || fail "the dry-run diff has no $edit"
done
pass "init --dry-run printed $(grep -c '^diff --git' "$WORK/dry-run.diff") file diffs and changed nothing"

# --- 3. init makes the edits; the ban list reports nothing --------------------
"$REPROIT" init --yes --sdk-path "$ROOT/crates/sdk" > "$WORK/init.out"
[ -f clippy.toml ] && [ -f build.rs ] && [ -f reproit.toml ] || fail "init wrote no setup files"
grep -q '^public_key = "age1pq1' reproit.toml || fail "init wrote no public key in reproit.toml"
# Init never prints the private key (trial 19). It names the key file and the
# CI step that copies it. The CLI reads the file, so the shell needs no key.
grep -q AGE-SECRET-KEY "$WORK/init.out" && fail "init printed a private key"
KEY_FILE="$(sed -n "s/^gh secret set REPROIT_PRIVATE_KEY < '\(.*\)'$/\1/p" "$WORK/init.out")"
[ -f "$KEY_FILE" ] || fail "init named no key file: $(cat "$WORK/init.out")"
unset REPROIT_PRIVATE_KEY
# The mask key, the server secret: init names its file and never prints it
# (trial 23). Without it the app does not record.
unset REPROIT_REDACT_KEY
redact_line="$(grep '^REPROIT_REDACT_KEY_FILE=' "$WORK/init.out" || true)"
[ -n "$redact_line" ] || fail "init named no mask key file: $(cat "$WORK/init.out")"
export "$redact_line"
grep -Eq '^[0-9a-f]{64}
cargo clippy -q --all-targets -- -D warnings 2> "$WORK/clippy.out" \
  || fail "clippy after init: $(cat "$WORK/clippy.out")"
grep -q disallowed "$WORK/clippy.out" && fail "clippy reports a bypass"
git add -A
git -c user.name=init-test -c user.email=init-test@example.test commit -qm "reproit init"
cargo build -q
pass "init edited $(git diff --name-only HEAD~1 | wc -l | tr -d ' ') files; clippy -D warnings is clean"

# --- 4. Record a planted bug and check it ----------------------------------------
"$EXAMPLES/services/dev" >/dev/null 2>&1
eval "$("$EXAMPLES/services/dev" env)"
REPROIT_MODE=record PORT="$PORT" ./target/debug/todo-axum >> "$WORK/app.log" 2>&1 &
APP_PID=$!
for _ in $(seq 1 100); do
  curl -s -o /dev/null "http://127.0.0.1:$PORT/health" && break
  sleep 0.1
done
# Bug D: the LEGACY coupon has no discount, and the route panics.
status="$(curl -s -o /dev/null -w "%{http_code}" -H 'Content-Type: application/json' \
  --data '{"code":"LEGACY","amount":100}' "http://127.0.0.1:$PORT/coupons/apply")"
[ "$status" = 500 ] || fail "bug D answered $status: $(tail -5 "$WORK/app.log")"
status="$(curl -s -o /dev/null -w "%{http_code}" -H 'Content-Type: application/json' \
  --data '{"code":"SAVE10","amount":100}' "http://127.0.0.1:$PORT/coupons/apply")"
[ "$status" = 200 ] || fail "SAVE10 answered $status: $(tail -5 "$WORK/app.log")"
sleep 2
# Ctrl-C is the app's own shutdown signal: serve then drains the captures.
kill -INT "$APP_PID"
wait "$APP_PID" || true
APP_PID=""
"$REPROIT" bugs --captures
id="$("$REPROIT" bugs --captures --json | jq -r \
  '[.[] | select(.route == "POST /coupons/apply" and .label == "failure")][0].id // empty')"
[ -n "$id" ] || fail "no capture of bug D: $(grep '^reproit' "$WORK/app.log")"
verdict="$("$REPROIT" --json check "$id" | jq -r '.[0].verdict')" || true
[ "$verdict" = still_fails ] || fail "reproit check $id gave $verdict"
pass "recorded bug D as $id, and reproit check gives still_fails"
ok="$("$REPROIT" bugs --captures --json | jq -r \
  '[.[] | select(.route == "POST /coupons/apply" and .label == "success")][0].id // empty')"
[ -n "$ok" ] || fail "no success capture of POST /coupons/apply"
verdict="$("$REPROIT" --json check "$ok" | jq -r '.[0].verdict')" || true
[ "$verdict" = same ] || fail "reproit check $ok gave $verdict"
pass "the coupon success $ok replays its tuple row: reproit check gives same"
 "$REPROIT_REDACT_KEY_FILE" || fail "the mask key file holds no key"
grep -qF "$(cat "$REPROIT_REDACT_KEY_FILE")" "$WORK/init.out" && fail "init printed the mask key"
cargo clippy -q --all-targets -- -D warnings 2> "$WORK/clippy.out" \
  || fail "clippy after init: $(cat "$WORK/clippy.out")"
grep -q disallowed "$WORK/clippy.out" && fail "clippy reports a bypass"
git add -A
git -c user.name=init-test -c user.email=init-test@example.test commit -qm "reproit init"
cargo build -q
pass "init edited $(git diff --name-only HEAD~1 | wc -l | tr -d ' ') files; clippy -D warnings is clean"

# --- 4. Record a planted bug and check it ----------------------------------------
"$EXAMPLES/services/dev" >/dev/null 2>&1
eval "$("$EXAMPLES/services/dev" env)"
REPROIT_MODE=record PORT="$PORT" ./target/debug/todo-axum >> "$WORK/app.log" 2>&1 &
APP_PID=$!
for _ in $(seq 1 100); do
  curl -s -o /dev/null "http://127.0.0.1:$PORT/health" && break
  sleep 0.1
done
# Bug D: the LEGACY coupon has no discount, and the route panics.
status="$(curl -s -o /dev/null -w "%{http_code}" -H 'Content-Type: application/json' \
  --data '{"code":"LEGACY","amount":100}' "http://127.0.0.1:$PORT/coupons/apply")"
[ "$status" = 500 ] || fail "bug D answered $status: $(tail -5 "$WORK/app.log")"
status="$(curl -s -o /dev/null -w "%{http_code}" -H 'Content-Type: application/json' \
  --data '{"code":"SAVE10","amount":100}' "http://127.0.0.1:$PORT/coupons/apply")"
[ "$status" = 200 ] || fail "SAVE10 answered $status: $(tail -5 "$WORK/app.log")"
sleep 2
# Ctrl-C is the app's own shutdown signal: serve then drains the captures.
kill -INT "$APP_PID"
wait "$APP_PID" || true
APP_PID=""
"$REPROIT" bugs --captures
id="$("$REPROIT" bugs --captures --json | jq -r \
  '[.[] | select(.route == "POST /coupons/apply" and .label == "failure")][0].id // empty')"
[ -n "$id" ] || fail "no capture of bug D: $(grep '^reproit' "$WORK/app.log")"
verdict="$("$REPROIT" --json check "$id" | jq -r '.[0].verdict')" || true
[ "$verdict" = still_fails ] || fail "reproit check $id gave $verdict"
pass "recorded bug D as $id, and reproit check gives still_fails"
ok="$("$REPROIT" bugs --captures --json | jq -r \
  '[.[] | select(.route == "POST /coupons/apply" and .label == "success")][0].id // empty')"
[ -n "$ok" ] || fail "no success capture of POST /coupons/apply"
verdict="$("$REPROIT" --json check "$ok" | jq -r '.[0].verdict')" || true
[ "$verdict" = same ] || fail "reproit check $ok gave $verdict"
pass "the coupon success $ok replays its tuple row: reproit check gives same"
