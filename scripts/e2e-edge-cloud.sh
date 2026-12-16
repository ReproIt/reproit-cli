#!/usr/bin/env bash
# End-to-end test of in-process edge capture with Repro It Cloud. It starts Docker Postgres and
# MinIO and the real reproit-cloud binary. A Cloudflare Worker (local workerd through `wrangler
# dev`, with a real local D1) wrapped in `withEdgeReproit` returns a 500. The Worker seals the
# capture with REPROIT_KEY and uploads it itself: no `reproit proxy` runs. The script checks that
# no secret is in plain text in Postgres or MinIO. A fresh folder then replays the capture from
# Cloud offline (still_fails, then fixed after the fix), keeps it, and `reproit check` passes.
# Needs Docker, cargo, node with npm (wrangler is installed into a temp folder), uv, git, curl,
# jq, and openssl. REPROIT_CLOUD_DIR is the reproit-cloud checkout (default: ../reproit-cloud).
set -euo pipefail
cd "$(dirname "$0")/.."
cli_dir="$PWD"
cloud_dir="$(cd "${REPROIT_CLOUD_DIR:-../reproit-cloud}" && pwd)"
project=reproit-edge-e2e
state="$(mktemp -d "${TMPDIR:-/tmp}/rp-edge.XXXXXX")"
pids=()
started_compose=0

say() { printf '\n== %s\n' "$*"; }
fail() {
  printf 'E2E FAILED: %s\n' "$*" >&2
  for log in "$state"/*.log; do [ -f "$log" ] && { echo "--- $log" >&2; tail -40 "$log" >&2; }; done
  exit 1
}
compose() { docker compose -p "$project" -f "$cloud_dir/docker-compose.yml" "$@"; }
cleanup() {
  for pid in "${pids[@]}"; do kill -TERM "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  if [ "$started_compose" = 1 ] && [ "${KEEP_SERVICES:-0}" != 1 ]; then
    compose down -v >/dev/null 2>&1 || true
  fi
  rm -rf "${state:?}"
}
trap cleanup EXIT
free_port() {
  uv run --no-project python -c \
    'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}
wait_http() { # url
  for _ in $(seq 1 600); do curl -fs -o /dev/null "$1" && return 0; sleep 0.1; done
  fail "no answer from $1"
}
expect() { # CODE CMD...: runs CMD, keeps its output in $state/out, and checks its exit code.
  local want="$1" code=0
  shift
  "$@" >"$state/out" 2>"$state/err" || code=$?
  cat "$state/out"
  [ "$code" = "$want" ] || { cat "$state/err" >&2; fail "$* exited $code, expected $want"; }
}

say "Build reproit-cloud, reproit, and the Node package"
cargo build --quiet --target-dir "$cloud_dir/target" --manifest-path "$cloud_dir/Cargo.toml"
cargo build --quiet -p reproit-cli --manifest-path "$cli_dir/Cargo.toml" --target-dir "$cli_dir/target"
export PATH="$cli_dir/target/debug:$PATH"
(cd "$cli_dir/sdk/node" && npm ci --no-audit --no-fund --silent && npm run --silent build)

say "Services: Postgres and MinIO (compose project $project)"
started_compose=1
compose up -d --wait
compose exec -T minio sh -c 'mc alias set local http://127.0.0.1:9000 reproit reproit-secret \
  >/dev/null && mc mb -p local/reproit-captures >/dev/null'
cloud_port="$(free_port)"
cloud="http://127.0.0.1:$cloud_port"
DATABASE_URL="postgres://reproit:reproit@$(compose port postgres 5432)/reproit" \
  PUBLIC_URL="$cloud" BIND="127.0.0.1:$cloud_port" REPROIT_DEV_AUTH=1 \
  REPROIT_SEAL_KEY="$(openssl rand -hex 32)" REPROIT_INSECURE_HOOKS=1 \
  S3_ENDPOINT="http://$(compose port minio 9000)" S3_REGION=us-east-1 \
  S3_BUCKET=reproit-captures S3_ACCESS_KEY_ID=reproit S3_SECRET_ACCESS_KEY=reproit-secret \
  RUST_LOG=warn "$cloud_dir/target/debug/reproit-cloud" 2>"$state/cloud.log" &
pids+=($!)
wait_http "$cloud/healthz"
jar="$state/cookies"
curl -fs -c "$jar" -o /dev/null "$cloud/app/login"
api_key="$(curl -fs -b "$jar" -H "Origin: $cloud" --data-urlencode name=e2e "$cloud/app/settings/keys" |
  grep -oE 'reproit_live_[0-9a-f]{64}' | head -1)"
[ -n "$api_key" ] || fail "no API key on the settings page"

say "A Worker with a local D1, wrapped in withEdgeReproit, under wrangler dev"
app="$state/shop"
mkdir -p "$app/node_modules/@reproit"
for dep in "$cli_dir"/sdk/node/node_modules/*; do
  [ "$(basename "$dep")" = "@reproit" ] || ln -s "$dep" "$app/node_modules/$(basename "$dep")"
done
ln -s "$cli_dir/sdk/node" "$app/node_modules/@reproit/node"
cat >"$app/package.json" <<'JSON'
{"name": "shop", "private": true, "type": "module"}
JSON
(cd "$state" && npm install --no-audit --no-fund --silent --prefix "$state/tools" wrangler) \
  >"$state/npm.log" 2>&1 || fail "cannot install wrangler"
wrangler="$state/tools/node_modules/.bin/wrangler"
cat >"$app/worker.mjs" <<'JS'
import { withEdgeReproit } from '@reproit/node/edge';

export default {
  fetch: withEdgeReproit(async (req, env) => {
    if (new URL(req.url).pathname === '/health') return new Response('ok');
    const order = await req.json();
    const { rate } = await (await fetch(`${env.RATES_URL}/rates`)).json();
    const row = await env.DB.prepare('SELECT price_cents FROM orders WHERE id = ?')
      .bind(order.id).first();
    const cents = row.price_cents.toFixed(0);
    return Response.json({ cents, rate, at: Date.now() });
  }, { service: 'shop' }),
};
JS
cat >"$app/wrangler.toml" <<'TOML'
name = "shop"
main = "worker.mjs"
compatibility_date = "2026-06-01"
compatibility_flags = ["nodejs_compat"]
[[d1_databases]]
binding = "DB"
database_name = "shop"
database_id = "local-shop"
TOML
(cd "$app" && "$wrangler" d1 execute DB --local --persist-to "$state/d1" --command \
  "CREATE TABLE orders (id INTEGER PRIMARY KEY, price_cents INTEGER); INSERT INTO orders VALUES (7, NULL), (8, 4900);") \
  >"$state/d1.log" 2>&1 || fail "cannot create the local D1"
rates_port="$(free_port)"
node -e 'require("http").createServer((q, r) => r.end("{\"rate\": 1.5}")).listen(+process.argv[1], "127.0.0.1")' \
  "$rates_port" 2>"$state/rates.log" &
rates_pid=$!
pids+=("$rates_pid")
rates_url="http://127.0.0.1:$rates_port"
wait_http "$rates_url/rates"

(cd "$app" && reproit init -- node node_modules/@reproit/node/dist/edge-run.js worker.mjs --d1 DB \
  >/dev/null)
cat >"$app/.reproit/config.toml" <<EOF
[app]
command = ["node", "node_modules/@reproit/node/dist/edge-run.js", "worker.mjs", "--d1", "DB"]

[proxy]
control = "127.0.0.1:0"
http = "127.0.0.1:0"

[sink]
kind = "cloud"
cloud_url = "$cloud"

[trace]
service = "shop"
EOF
REPROIT_KEY="$(cat "$app/.reproit/local.key")"
export REPROIT_KEY REPROIT_API_KEY="$api_key"
worker_port="$(free_port)"
(cd "$app" && exec "$wrangler" dev --port "$worker_port" --persist-to "$state/d1" \
  --var "REPROIT_KEY:$REPROIT_KEY" --var "REPROIT_API_KEY:$api_key" \
  --var "REPROIT_CLOUD_URL:$cloud" --var "RATES_URL:$rates_url") >"$state/wrangler.log" 2>&1 &
pids+=($!)
wait_http "http://127.0.0.1:$worker_port/health"

header_secret=sk_live_e2eHeaderSecret0001
body_secret=tok-e2e-body-secret-0002
plain_marker=plain-marker-e2e-0003
order() { # id
  curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:$worker_port/orders" \
    -H "authorization: Bearer $header_secret" -H 'content-type: application/json' \
    -d "{\"id\": $1, \"token\": \"$body_secret\", \"note\": \"$plain_marker\"}"
}
[ "$(order 8)" = 200 ] || fail "the priced order did not answer 200"
[ "$(order 7)" = 500 ] || fail "the order without a price did not answer 500"

say "Cloud has the capture the Worker uploaded itself, sealed as RPIT1"
captures="[]"
for _ in $(seq 1 100); do
  captures="$(curl -fs -H "authorization: Bearer $api_key" "$cloud/v1/captures")"
  [ "$(echo "$captures" | jq length)" = 1 ] && break
  sleep 0.1
done
echo "$captures" | jq -c '.[] | {id, route: .summary, error_fingerprint, count}'
[ "$(echo "$captures" | jq length)" = 1 ] || fail "expected 1 capture in Cloud"
id="$(echo "$captures" | jq -r '.[0].id')"
blob_url="$(curl -fs -H "authorization: Bearer $api_key" "$cloud/v1/captures/$id/download-url" |
  jq -r .url)"
[ "$(curl -fs "$blob_url" | head -c 5)" = RPIT1 ] || fail "the blob is not a sealed capture"
compose cp minio:/data "$state/minio" >/dev/null
find "$state/minio/reproit-captures/captures" -path "*/$id.cap*" | grep -q . ||
  fail "no object captures/<org>/$id.cap in MinIO"

say "No secret in plain text in Postgres or MinIO"
compose exec -T postgres pg_dump -U reproit reproit >"$state/db.sql"
grep -qF "$id" "$state/db.sql" || fail "the database dump does not hold the capture id"
for secret in "$header_secret" "$body_secret" "$plain_marker" "$REPROIT_KEY"; do
  if grep -rqF "$secret" "$state/db.sql" "$state/minio"; then fail "found $secret in plain text"; fi
done
echo "0 plaintext hits for 4 secrets and markers"

say "A fresh folder replays $id from Cloud offline"
kill "$rates_pid"
wait "$rates_pid" 2>/dev/null || true
fresh="$state/fresh"
mkdir -p "$fresh/.reproit"
cp -R -P "$app/node_modules" "$fresh/node_modules"
cp "$app/worker.mjs" "$app/package.json" "$fresh/"
cp "$app/.reproit/config.toml" "$fresh/.reproit/"
printf 'node_modules/\n.reproit/cache/\n' >"$fresh/.gitignore"
cd "$fresh"
git init -q -b main
git add -A
git -c user.name=e2e -c user.email=e2e@example.com commit -qm "shop"
export RATES_URL="$rates_url"
expect 1 reproit "$id" --json
grep -q '"result":"still_fails"' "$state/out" || fail "the replay is not still_fails"
grep -q '"upstream_sockets":0' "$state/out" || fail "the replay opened an upstream socket"
perl -pi -e 's/row\.price_cents\.toFixed\(0\)/(row.price_cents ?? 0).toFixed(0)/' worker.mjs
expect 0 reproit "$id" --json
grep -q '"result":"fixed"' "$state/out" || fail "the replay is not fixed"
expect 0 reproit keep "$id"
git add -A
git -c user.name=e2e -c user.email=e2e@example.com commit -qm "fix: an order without a price"
expect 0 reproit check
grep -q 'PASS (1 checks)' "$state/out" || fail "check did not PASS"
say "edge e2e passed: still_fails -> fixed -> keep -> check PASS"
