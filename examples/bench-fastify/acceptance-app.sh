# App hooks for examples/bench.sh bench-fastify. Sourced, not run.
#
# The gate of this app is CPU, not p99: record mode may add at most
# CPU_GATE_US of process CPU per request over off mode (docs/design.md,
# "Overhead"). It needs only Postgres and Redis, on loopback ports, so it
# runs on a host without the edge proxy. In a copy without git, set
# REPROIT_REVISION, or the SDK does not record and the run fails.

APP_PID=""
CPU_GATE_US="${CPU_GATE_US:-150}"
# Record mode may lower the throughput at SAT_CONCURRENCY by at most this
# many percent (decision 326).
SAT_GATE_PERCENT="${SAT_GATE_PERCENT:-30}"
# The saturation load is the trial-shaped write, with no outbound call that
# the load script serves on the same CPUs.
SAT_ROUTE="${SAT_ROUTE:-orders}"
# The gate is the steady-state cost of each request (bench.sh WARMUP). On
# the DGX both modes still got cheaper up to 5,000 warm-up requests, and the
# difference stayed flat from there to 20,000 (decision 209).
WARMUP="${WARMUP:-5000}"
LOAD="$DIR/load.mjs"
# As in a deployment that follows the README: the key also turns on the
# subject index, so its cost counts.
REPROIT_REDACT_KEY="${REPROIT_REDACT_KEY:-$(openssl rand -hex 32)}"
export REPROIT_REDACT_KEY

start_services() {
  local compose=(docker compose -f "$EXAMPLES/services/compose.yml")
  "${compose[@]}" up -d --wait postgres redis >/dev/null
  DATABASE_URL="postgres://todo:todo-dev-password@127.0.0.1:$("${compose[@]}" port postgres 5432 | sed 's/.*://')/todo"
  REDIS_URL="redis://127.0.0.1:$("${compose[@]}" port redis 6379 | sed 's/.*://')"
  export DATABASE_URL REDIS_URL
}

build_app() {
  local native="build:native"
  [ -n "${RELEASE:-}" ] && native="build:native:release"
  (cd "$ROOT/sdk-ts" && npm run --silent "$native" >/dev/null && npm run --silent build)
  (cd "$DIR" && npm install --silent >/dev/null)
}

# start_app MODE PORT: starts the app and waits until it serves. The load
# script serves the payment API on PORT + 1.
start_app() {
  export PAYMENTS_PORT="$(( $2 + 1 ))"
  (cd "$DIR" && REPROIT_MODE="$1" PORT="$2" PAYMENTS_URL="http://127.0.0.1:$PAYMENTS_PORT" \
    exec node src/server.ts) >> "$WORK/app.log" 2>&1 &
  APP_PID=$!
  for _ in $(seq 1 100); do
    curl -s -o /dev/null "http://127.0.0.1:$2/health" && return 0
    sleep 0.1
  done
  fail "the app did not start: $(tail -5 "$WORK/app.log")"
}

stop_app() {
  if [ -n "$APP_PID" ]; then
    kill "$APP_PID" 2>/dev/null || true
    wait "$APP_PID" 2>/dev/null || true
    APP_PID=""
  fi
}
