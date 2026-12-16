#!/usr/bin/env bash
# The billing-cascade demo and golden end-to-end test of `reproit trace`. See README.md in this folder.
# A Stripe webhook reaches checkout-api (Node, Hono), which calls billing-svc (Python, FastAPI).
# billing-svc fails, so checkout-api fails too. The script records both services, stops every
# dependency, replays the trace offline, fixes only billing-svc, keeps the trace as a check, and
# then reverts the fix to show the check catch the regression. It exits non-zero on any surprise.
set -euo pipefail

demo="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$demo/../.." && pwd)"
checkout="$demo/checkout-api"
billing="$demo/billing-svc"
# A short path: Postgres puts its Unix socket here, and macOS limits that path to 103 bytes.
state="$(mktemp -d /tmp/rpdemo.XXXXXX)"
pids=()

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
fail() {
  printf '\033[31mDEMO FAILED: %s\033[0m\n' "$*" >&2
  exit 1
}
cleanup() {
  for pid in "${pids[@]}"; do kill -TERM "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  for dir in svc svc2; do
    "$repo/scripts/e2e-services.sh" stop "${state:?}/$dir" >/dev/null 2>&1 || true
  done
  if [ -f "${state:?}/checkout.toml" ]; then
    cp "${state:?}/checkout.toml" "$checkout/.reproit/config.toml"
    cp "${state:?}/billing.toml" "$billing/.reproit/config.toml"
  fi
  if [ -f "${state:?}/app.py" ]; then cp "${state:?}/app.py" "$billing/app.py"; fi
  rm -rf "${state:?}"
}
trap cleanup EXIT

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

say "Setup: build reproit and the shims, install both services"
for port in 8101 8102 8103; do
  if (echo >"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then fail "port $port is in use"; fi
done
cargo build --release --quiet -p reproit-cli --manifest-path "$repo/Cargo.toml"
export PATH="$repo/target/release:$PATH"
(cd "$repo/sdk/node" && npm install --silent && npm run build --silent)
(cd "$checkout" && npm install --silent)
(cd "$billing" && uv sync --frozen --quiet)
rm -rf "${checkout:?}/.reproit/captures" "${checkout:?}/.reproit/checks"
rm -rf "${billing:?}/.reproit/captures" "${billing:?}/.reproit/checks"
(cd "$checkout" && reproit init >/dev/null)
(cd "$billing" && reproit init >/dev/null)
cp "$billing/app.py" "$state/app.py"

# start_production DIR: Postgres, Redis, the Stripe API, and both services behind reproit proxy.
start_production() {
  eval "$("$repo/scripts/e2e-services.sh" start "$1" | sed 's/^/export /')"
  psql -q "$DATABASE_URL" <<'SQL'
CREATE TABLE orders (id int PRIMARY KEY, customer_id text NOT NULL, total_cents int NOT NULL,
  currency text NOT NULL);
INSERT INTO orders VALUES (41, 'cus_vip', 12000, 'eur'), (42, 'cus_plain', 4900, 'eur'),
  (43, 'cus_promo', 10000, 'eur');
CREATE TABLE tax_rates (currency text PRIMARY KEY, rate_bps int NOT NULL);
INSERT INTO tax_rates VALUES ('eur', 1900);
SQL
  uv run --no-project "$demo/stripe-mock.py" 8103 &
  pids+=($!)
  (cd "$billing" && STRIPE_API=http://127.0.0.1:8103 PORT=8102 \
    exec reproit proxy -- uv run --frozen --quiet app.py) 2>"$state/billing.log" &
  pids+=($!)
  (cd "$checkout" && BILLING_URL=http://127.0.0.1:8102 PORT=8101 \
    exec reproit proxy -- node server.mjs) 2>"$state/checkout.log" &
  pids+=($!)
  wait_port 8103
  wait_port 8102
  wait_port 8101
}

stop_production() {
  for pid in "${pids[@]}"; do kill -TERM "$pid"; done
  wait "${pids[@]}" 2>/dev/null || true
  pids=()
}

say "Production: Postgres, Redis, the Stripe API, and both services, each behind reproit proxy"
start_production "$state/svc"

webhook() { # event id, order id
  curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:8101/webhooks/stripe \
    -H 'content-type: application/json' \
    -d "{\"id\":\"$1\",\"type\":\"checkout.session.completed\",
         \"data\":{\"object\":{\"metadata\":{\"order_id\":\"$2\"}}}}"
}
status="$(webhook evt_ok 41)"
echo "order 41 (customer with a coupon): HTTP $status"
[ "$status" = 200 ] || fail "the good order got $status"
status="$(webhook evt_outage 42)"
echo "order 42 (customer without a coupon): HTTP $status"
[ "$status" = 500 ] || fail "the outage order got $status"
stop_production

say "The captures: one per service, joined by the trace ID from x-reproit-trace"
(cd "$checkout" && reproit list)
(cd "$billing" && reproit list)
trace="$(cd "$checkout" && reproit list --json | jq -r '.bugs[0].trace_id')"
billing_trace="$(cd "$billing" && reproit list --json | jq -r '.bugs[0].trace_id')"
[ "$trace" = "$billing_trace" ] || fail "trace IDs differ: $trace and $billing_trace"

say "Stop every dependency: Postgres, Redis, and the Stripe API"
"$repo/scripts/e2e-services.sh" stop "$state/svc"
if (echo >"/dev/tcp/127.0.0.1/8103") 2>/dev/null; then fail "the Stripe API still runs"; fi

say "Replay the whole trace offline"
cd "$checkout"
start=$SECONDS
expect 1 reproit trace "$trace"
echo "(replayed in $((SECONDS - start)) s)"
grep -q 'checkout-api -> billing-svc: 500 -> still_fails' "$state/out" || fail "no billing line"
grep -q 'upstream_sockets 0)' "$state/out" || fail "replay opened upstream sockets"

say "The same trace replay through the MCP trace tool"
call="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"trace\",
  \"arguments\":{\"trace_id\":\"$trace\"}}}"
mcp="$(echo "$call" | tr -d '\n' | reproit mcp 2>/dev/null | jq -r '.result.content[0].text')"
echo "$mcp" | jq -c '{result, trace_id, upstream_sockets}'
echo "$mcp" | jq -e --arg t "$trace" '.result == "still_fails" and .trace_id == $t and
  .upstream_sockets == 0' >/dev/null || fail "the MCP trace tool did not give still_fails"

say "Fix billing-svc only: no coupon means no discount"
perl -pi -e 's/customer\["discount"\]\["coupon"\]\["percent_off"\]/(customer["discount"] or {"coupon": {"percent_off": 0}})["coupon"]["percent_off"]/' "$billing/app.py"
diff -u "$state/app.py" "$billing/app.py" || true
expect 0 reproit trace "$trace"
grep -q 'checkout-api -> billing-svc: 200 -> fixed' "$state/out" || fail "billing is not fixed"

say "Keep the trace as a named check, and run the checks as CI would"
expect 0 reproit keep "$trace" --name "billing cascade"
expect 0 reproit check
grep -qF "PASS trace billing cascade ($trace)" "$state/out" || fail "check did not name the trace"

say "Revert the fix: the check catches the regression"
cp "$state/app.py" "$billing/app.py"
expect 1 reproit check
grep -qF "REGRESSION trace billing cascade ($trace): still_fails" "$state/out" ||
  fail "check did not report the regression"
grep -q 'checkout-api -> billing-svc: 500 -> still_fails' "$state/out" || fail "no billing line"
expect 0 reproit rename "$trace" ""
grep -qF "unnamed trace $trace" "$state/out" || fail "rename did not clear the trace name"
rm -rf "${checkout:?}/.reproit/checks"

say "Tail capture: billing-svc answers 200 with bad data, and checkout-api fails on it"
# Both services share one sink folder. billing-svc has no failure of its own, so it learns from
# the marker that checkout-api writes next to its failure capture, and flushes its buffered 200.
cp "$checkout/.reproit/config.toml" "$state/checkout.toml"
cp "$billing/.reproit/config.toml" "$state/billing.toml"
shared="$state/shared"
for config in "$checkout/.reproit/config.toml" "$billing/.reproit/config.toml"; do
  printf '\n[sink]\npath = "%s"\n' "$shared" >>"$config"
done
perl -pi -e 's/^(service = "billing-svc")$/$1\ntail_capture_secs = 30/' \
  "$billing/.reproit/config.toml"
start_production "$state/svc2"
status="$(webhook evt_promo 43)"
echo "order 43 (a coupon of 150 percent): HTTP $status"
[ "$status" = 500 ] || fail "the bad-data order got $status"
for _ in $(seq 1 100); do
  [ "$(find "$shared" -name '*.cap' | wc -l)" -ge 2 ] && break
  sleep 0.1
done
stop_production
[ "$(find "$shared" -name '*.cap' | wc -l)" -eq 2 ] || fail "expected the two captures of one trace"
trace="$(cd "$checkout" && reproit list --json | jq -r '.bugs[0].trace_id')"
"$repo/scripts/e2e-services.sh" stop "$state/svc2"

say "Replay the trace offline: billing-svc's 200 is in the trace"
cd "$checkout"
expect 1 reproit trace "$trace"
grep -q 'checkout-api -> billing-svc: 200 -> pass' "$state/out" || fail "no billing 200 line"
grep -q 'upstream_sockets 0)' "$state/out" || fail "replay opened upstream sockets"

say "Fix billing-svc only: clamp the coupon to 100 percent"
perl -pi -e 's/^(    percent_off = )(.*)$/$1min(max($2, 0), 100)/' "$billing/app.py"
diff -u "$state/app.py" "$billing/app.py" || true
expect 0 reproit trace "$trace"
grep -q "trace $trace: fixed" "$state/out" || fail "the trace is not fixed"
grep -q 'checkout-api -> billing-svc: 200 -> fixed' "$state/out" || fail "billing is not fixed"
cp "$state/app.py" "$billing/app.py"
cp "$state/checkout.toml" "$checkout/.reproit/config.toml"
cp "$state/billing.toml" "$billing/.reproit/config.toml"
rm -rf "${checkout:?}/.reproit/checks"

say "DEMO PASSED in $SECONDS s"
