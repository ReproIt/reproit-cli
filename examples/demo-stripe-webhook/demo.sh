#!/usr/bin/env bash
# The Stripe webhook demo: a redelivered `customer.subscription.updated` event bills the same
# proration twice. reproit.assert sees the second charge, production still answers 200, and a
# capture is written. The script replays the capture offline, adds a success check for the happy
# path, applies fix.patch, keeps both checks, and then shows `reproit check` catch regressions.
# It exits non-zero on any surprise.
set -euo pipefail

demo="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$demo/../.." && pwd)"
# A short path: Postgres puts its Unix socket here, and macOS limits that path to 103 bytes.
state="$(mktemp -d /tmp/rpstripe.XXXXXX)"
pids=()

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
fail() {
  printf '\033[31mDEMO FAILED: %s\033[0m\n' "$*" >&2
  exit 1
}
cleanup() {
  for pid in "${pids[@]}"; do kill -TERM "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  "$repo/scripts/e2e-services.sh" stop "${state:?}/svc" >/dev/null 2>&1 || true
  if [ -f "${state:?}/server.mjs" ]; then cp "${state:?}/server.mjs" "$demo/server.mjs"; fi
  rm -rf "${demo:?}/.reproit/checks" "${state:?}"
}
trap cleanup EXIT

free_port() {
  node -e 's=require("net").createServer().listen(0,"127.0.0.1",()=>{
    console.log(s.address().port); s.close()})'
}
wait_port() {
  for _ in $(seq 1 300); do
    (echo >"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 0.1
  done
  fail "nothing listens on port $1"
}
# expect CODE CMD...: runs CMD, prints its output, and checks its exit code.
expect() {
  local want="$1" code=0
  shift
  "$@" >"$state/out" 2>"$state/err" || code=$?
  cat "$state/out"
  [ "$code" = "$want" ] || { cat "$state/err" >&2; fail "$* exited $code, expected $want"; }
}

say "Setup: build reproit and the Node shim, install the webhook service"
for port in 7610 7611 7612 7613 7614 7615; do
  if (echo >"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then fail "port $port is in use"; fi
done
cargo build --quiet -p reproit-cli --manifest-path "$repo/Cargo.toml"
export PATH="$repo/target/debug:$PATH"
(cd "$repo/sdk/node" && npm install --silent && npm run build --silent)
(cd "$demo" && npm install --silent)
rm -rf "${demo:?}/.reproit/captures" "${demo:?}/.reproit/checks"
cd "$demo"
reproit init >/dev/null
cp server.mjs "$state/server.mjs"
start=$SECONDS

say "Production: Postgres, a Stripe API mock, and the service behind reproit proxy"
eval "$("$repo/scripts/e2e-services.sh" start "$state/svc" | sed 's/^/export /')"
unset REDIS_URL
psql -q "$DATABASE_URL" -c 'CREATE TABLE stripe_events (id text PRIMARY KEY,
  received_at timestamptz NOT NULL DEFAULT now())'
stripe_port="$(free_port)"
app_port="$(free_port)"
node stripe-mock.mjs "$stripe_port" &
pids+=($!)
STRIPE_API="http://127.0.0.1:$stripe_port" STRIPE_SECRET_KEY=sk_test_placeholder \
  PORT="$app_port" reproit proxy -- node server.mjs 2>"$state/proxy.log" &
pids+=($!)
wait_port "$stripe_port"
wait_port "$app_port"

deliver() {
  curl -s -w ' HTTP %{http_code}' -X POST "http://127.0.0.1:$app_port/webhooks/stripe" \
    -H 'content-type: application/json' --data-binary @event.json
}
first="$(deliver)"
echo "delivery:   $first"
again="$(deliver)"
echo "redelivery: $again"
[[ "$first $again" == *"HTTP 200"*"HTTP 200" ]] || fail "a delivery did not answer 200"
for pid in "${pids[@]}"; do kill -TERM "$pid"; done
wait "${pids[@]}" 2>/dev/null || true
pids=()

say "The capture: Stripe got 200 every time, but the assert saw the double charge"
reproit list | tee "$state/out"
grep -q 'assertion: event evt_1QdemoUpgrade billed twice' "$state/out" || fail "no assert reason"
bug="$(reproit list --json | jq -r '.bugs[0].id')"
count="$(reproit list --json | jq '.bugs | length')"
[ "$count" = 1 ] || fail "expected 1 capture, got $count"

say "Stop Postgres and the Stripe mock, then replay offline"
"$repo/scripts/e2e-services.sh" stop "$state/svc"
if (echo >"/dev/tcp/127.0.0.1/$stripe_port") 2>/dev/null; then fail "the Stripe mock still runs"; fi
code=0
reproit "$bug" --json >"$state/out" || code=$?
[ "$code" = 1 ] || fail "replay exited $code, expected 1"
jq -r '"\(.id) \(.result): status \(.status), \(.error.kind): \(.error.message)
upstream_sockets \(.upstream_sockets)"' "$state/out"
jq -e '.result == "still_fails" and .upstream_sockets == 0' "$state/out" >/dev/null ||
  fail "offline replay did not give still_fails with upstream_sockets 0"

say "A success check for the happy path: one delivery, one invoice item, HTTP 200"
expect 0 reproit create success-spec.json --success --name webhook-happy-path
happy="$(sed -n 's/^reproit keep //p' "$state/out")"
[ -n "$happy" ] || fail "create printed no capture id"
expect 0 reproit "$happy"
grep -q pass "$state/out" || fail "the success check did not pass"

say "Apply fix.patch: claim the event before the charge"
patch -s server.mjs fix.patch
cat fix.patch
expect 0 reproit "$bug"
grep -q fixed "$state/out" || fail "the fix did not give fixed"

say "Keep both, and run the checks as CI would"
expect 0 reproit keep "$bug"
expect 0 reproit keep "$happy"
expect 0 reproit check
grep -q "^PASS \[bug\]" "$state/out" || fail "no PASS [bug] line"
grep -q "^PASS \[success\] webhook-happy-path ($happy)" "$state/out" || fail "no PASS [success]"

say "Revert the fix: the bug check catches the double charge"
cp "$state/server.mjs" server.mjs
expect 1 reproit check
grep -q "^REGRESSION \[bug\]" "$state/out" || fail "no REGRESSION [bug] line"

say "Fix again, but read the deprecated subscription.plan field: the success check catches it"
patch -s server.mjs fix.patch
perl -pi -e 's/sub\.items\.data\[0\]\.price/sub.plan/' server.mjs
expect 1 reproit check
grep -q "^REGRESSION \[success\] webhook-happy-path" "$state/out" || fail "no REGRESSION [success]"

echo "build and install: $start s, demo: $((SECONDS - start)) s"
say "DEMO PASSED in $SECONDS s"
