#!/usr/bin/env bash
# The record-mode overhead benchmark of the reference scenario. It runs the
# same load against the app in off mode and in record mode, in 30
# interleaved rounds by default, and gates on the median p99 of each mode.
# With 10 rounds the median moved from 135 to 158 us of added CPU between
# runs of one source, so a gate at 150 us gave either result (decision 330).
#
#   examples/bench.sh todo-axum|todo-express|bench-fastify [ROUNDS] [REQUESTS] [CONCURRENCY] [RATE]
#
# bench-fastify is the Node.js CPU gate: a Fastify checkout with Postgres,
# Redis, and two outbound HTTP calls per request, at sample 1.0. Record mode
# may add at most CPU_GATE_US (150) of CPU per request over off mode: the
# median of the paired differences of the rounds, because the machine drifts
# during a run. WARMUP requests (an app may set it) run before each mode is
# measured, so JIT compilation is not counted.
# Its load script (load.mjs) takes no RATE, and its p99 is reported, not
# gated. It needs only Postgres and Redis on loopback ports.
#
# With RATE (requests per second) the load is open-loop; see bench.mjs.
# BENCH_ROUTE=/health (an env variable) loads one GET route only.
# SAMPLES (for example SAMPLES="0.1 0.01") adds one record-mode run with
# `[record] sample` at each value to every round. Each mode also prints its
# median throughput at CONCURRENCY.
# Throughput at saturation (decision 258): after each measured load, the same
# warm app gets REQUESTS more in a closed loop at SAT_CONCURRENCY (default 24,
# 0 turns it off). The CPU gate at a moderate load did not show that record
# mode halved the peak of a Node.js app. With SAT_GATE_PERCENT (an app may set
# it), record mode may lower it by at most that many percent: the median of
# the paired losses of the rounds (decision 326).
# Record mode seals and uploads its captures, with a key pair made for the
# run. It also prints the median process CPU per request of each mode,
# which is steadier than p99 (see "Overhead" in docs/design.md). The CPU
# time comes from `ps` on macOS and from /proc on Linux, both to 10 ms.
#
# A run counts only on a quiet machine (decision 181). Before the first
# round the 1-minute load average must fall to QUIET_LOAD (default: one
# fifth of the CPUs) within QUIET_WAIT_S (default 600), with no compiler
# running. A compiler that starts during the run also ends it. A run that
# is not quiet exits 3 and gives no result.
set -euo pipefail

APP="${1:?usage: bench.sh todo-axum|todo-express|bench-fastify [ROUNDS] [REQUESTS] [CONCURRENCY]}"
ROUNDS="${2:-30}"
REQUESTS="${3:-4000}"
CONCURRENCY="${4:-8}"
RATE="${5:-0}"
SAT_CONCURRENCY="${SAT_CONCURRENCY:-24}"
[[ "$SAT_CONCURRENCY" =~ ^[0-9]+$ ]] || { echo "FAIL SAT_CONCURRENCY must be a whole number" >&2; exit 1; }
# The targets from docs/design.md (decision 47): 5% for Rust, 10% for
# Node.js, at concurrency 8.
case "$APP" in
  todo-express) DEFAULT_TARGET=10 ;;
  *) DEFAULT_TARGET=5 ;;
esac
TARGET_PERCENT="${TARGET_PERCENT:-$DEFAULT_TARGET}"
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
DIR="$EXAMPLES/$APP"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-bench.XXXXXX")"
PORT="${PORT:-18290}"

fail() { echo "FAIL $*" >&2; exit 1; }
not_quiet() { echo "NOT QUIET $*: this run does not count" >&2; exit 3; }
CPUS="$(getconf _NPROCESSORS_ONLN)"
QUIET_LOAD="${QUIET_LOAD:-$(( CPUS / 5 ))}"
QUIET_WAIT_S="${QUIET_WAIT_S:-600}"
[[ "$QUIET_LOAD" =~ ^[0-9]+$ && "$QUIET_WAIT_S" =~ ^[0-9]+$ ]] \
  || fail "QUIET_LOAD and QUIET_WAIT_S must be whole numbers"
load_1m() { uptime | sed -E 's/.*load averages?: *([0-9.]+).*/\1/'; }
# Another build on the machine moves p99 by more than the target.
compiling() { pgrep -x 'rustc|cc|clang|ld|cargo|tsc|esbuild' >/dev/null; }
wait_quiet() {
  local waited=0
  while compiling || ! awk -v l="$(load_1m)" -v q="$QUIET_LOAD" 'BEGIN { exit !(l <= q) }'; do
    (( waited < QUIET_WAIT_S )) \
      || not_quiet "load $(load_1m) above $QUIET_LOAD, or a compiler runs, after ${QUIET_WAIT_S}s"
    sleep 10
    waited=$(( waited + 10 ))
  done
  echo "bench: quiet, load $(load_1m) (limit $QUIET_LOAD) after ${waited}s"
}
# shellcheck source=/dev/null
source "$DIR/acceptance-app.sh"
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"
trap 'stop_app; restore_configs; rm -rf "${WORK:?}"' EXIT

LOAD="${LOAD:-$EXAMPLES/bench.mjs}"
if declare -F start_services >/dev/null; then
  start_services
else
  "$EXAMPLES/services/dev" >/dev/null
  eval "$("$EXAMPLES/services/dev" env)"
  # A proxy that has just started routes no host yet, so wait for it. 409
  # means the bucket is already there. Without the bucket every upload fails,
  # and the gate finds out only after the last round.
  code=000
  for _ in $(seq 1 30); do
    code="$(curl -s -o /dev/null -w "%{http_code}" --aws-sigv4 "aws:amz:$AWS_REGION:s3" \
      --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" -X PUT "$S3_ENDPOINT/captures")" || true
    [[ "$code" == 200 || "$code" == 409 ]] && break
    sleep 1
  done
  [[ "$code" == 200 || "$code" == 409 ]] \
    || fail "cannot make the captures bucket at $S3_ENDPOINT: HTTP $code"
fi
(cd "$ROOT" && cargo build -q -p reproit-cli)
seal_config "$DIR/reproit.toml"
cd "$DIR"
RELEASE=1 build_app

# The CPU time of a process in milliseconds. Linux `ps` gives only whole
# seconds, so on Linux the user and system clock ticks come from /proc
# (fields 14 and 15, counted after the command name). macOS `ps` gives
# [[dd-]hh:]mm:ss.cc.
cpu_ms() {
  if [ -r "/proc/$1/stat" ]; then
    awk -v hz="$(getconf CLK_TCK)" '{ sub(/^.*\) /, ""); printf "%d", ($12 + $13) * 1000 / hz }' \
      "/proc/$1/stat"
    return
  fi
  ps -o time= -p "$1" | tr -- '-' ':' |
    awk -F: '{ s = 0; for (i = 1; i <= NF; i++) s = s * 60 + $i; printf "%d", s * 1000 }'
}

# A record run that does not record would pass the gate: the SDK writes
# why and the app serves on. In a copy without git, set REPROIT_REVISION.
record_is_on() {
  local off
  off="$(grep "record mode is off" "$WORK/app.log" | tail -1)" || return 0
  fail "$off"
}

# One config for each mode: the sealed one, and one more for each sample.
# Each run copies its config into place. restore_configs puts the committed
# file back at exit.
MODES=(off record)
cp "$DIR/reproit.toml" "$WORK/off.toml"
cp "$DIR/reproit.toml" "$WORK/record.toml"
for sample in ${SAMPLES:-}; do
  [[ "$sample" =~ ^(0(\.[0-9]+)?|1(\.0+)?)$ ]] || fail "SAMPLES: $sample is not 0.0 to 1.0"
  printf '\n[record]\nsample = %s\n' "$sample" | cat "$WORK/record.toml" - > "$WORK/sample-$sample.toml"
  MODES+=("sample-$sample")
done

wait_quiet
for round in $(seq 1 "$ROUNDS"); do
  for mode in "${MODES[@]}"; do
    ! compiling || not_quiet "a compiler started in round $round"
    cp "$WORK/$mode.toml" "$DIR/reproit.toml"
    app_mode="record"
    [ "$mode" = off ] && app_mode="off"
    RELEASE=1 start_app "$app_mode" "$PORT"
    [ "$app_mode" = off ] || record_is_on
    # Warm-up requests compile the code paths first, so CPU and latency are
    # the steady state of a long-running server.
    if (( ${WARMUP:-0} > 0 )); then
      node "$LOAD" "http://127.0.0.1:$PORT" "$WARMUP" "$CONCURRENCY" "$RATE" >/dev/null
    fi
    before="$(cpu_ms "$APP_PID")"
    node "$LOAD" "http://127.0.0.1:$PORT" "$REQUESTS" "$CONCURRENCY" "$RATE" > "$WORK/$mode-$round.load"
    used="$(( $(cpu_ms "$APP_PID") - before ))"
    sat="{}"
    if (( SAT_CONCURRENCY > 0 )); then
      sat="$(LOAD_ROUTE="${SAT_ROUTE:-}" node "$LOAD" "http://127.0.0.1:$PORT" "$REQUESTS" \
        "$SAT_CONCURRENCY" 0 |
        jq -c "{sat_rps: .rps, sat_p99: .p99}")"
    fi
    stop_app
    jq -c --argjson cpu "$(( used * 1000 / REQUESTS ))" --argjson sat "$sat" \
      '. + {cpu_us: $cpu} + $sat' "$WORK/$mode-$round.load" \
      > "$WORK/$mode-$round.json"
    echo "round $round $mode $(cat "$WORK/$mode-$round.json")"
  done
done

# The record runs must have made captures that open with the run key.
cp "$WORK/record.toml" "$DIR/reproit.toml"
CAPTURES="$("${REPROIT:-$ROOT/target/debug/reproit}" bugs --captures --json | jq length)" \
  || fail "the captures of the record runs do not open"
(( CAPTURES > 0 )) || fail "the record runs made no captures: record mode did not record"
echo "bench: the record runs made $CAPTURES captures"

median() { # MODE FIELD
  cat "$WORK/$1"-*.json | jq -s --arg f "$2" '[.[][$f]] | sort | .[(length / 2 | floor)]'
}
median_p99() { median "$1" p99; }
OFF="$(median_p99 off)"
RECORD="$(median_p99 record)"
ADDED="$(jq -n --argjson off "$OFF" --argjson record "$RECORD" '(($record - $off) / $off * 100 * 100 | round) / 100')"
ADDED_US="$(jq -n --argjson off "$OFF" --argjson record "$RECORD" '($record - $off) * 1000 | round')"
echo "bench: load at the end $(load_1m) (the bench itself adds load)"
echo "median p99: off ${OFF} ms, record ${RECORD} ms, added ${ADDED}% (${ADDED_US} us; target <= ${TARGET_PERCENT}%)"
echo "median CPU per request: off $(median off cpu_us) us, record $(median record cpu_us) us"
for mode in "${MODES[@]}"; do
  echo "median $mode: $(median "$mode" rps) requests/s, CPU $(median "$mode" cpu_us) us, p99 $(median "$mode" p99) ms"
done
if (( SAT_CONCURRENCY > 0 )); then
  SAT_OFF="$(median off sat_rps)"
  SAT_RECORD="$(median record sat_rps)"
  SAT_LOST="$(jq -n --argjson off "$SAT_OFF" --argjson record "$SAT_RECORD" \
    '(($off - $record) / $off * 1000 | round) / 10')"
  echo "median throughput at concurrency $SAT_CONCURRENCY: off $SAT_OFF, record $SAT_RECORD" \
    "requests/s, $SAT_LOST% lower"
fi
SAT_FAILED=""
if [ -n "${SAT_GATE_PERCENT:-}" ]; then
  [[ "$SAT_GATE_PERCENT" =~ ^[0-9]+$ ]] && (( SAT_CONCURRENCY > 0 )) \
    || fail "SAT_GATE_PERCENT must be a whole number, with SAT_CONCURRENCY above 0"
  # Paired, as the CPU gate: a machine that drifts moves both modes of a round alike.
  SAT_LOSS="$(for round in $(seq 1 "$ROUNDS"); do
    jq -s '(.[0].sat_rps - .[1].sat_rps) / .[0].sat_rps * 100' "$WORK/off-$round.json" "$WORK/record-$round.json"
  done | sort -n | awk '{ v[NR] = $1 } END { printf "%.1f", v[int(NR / 2) + 1] }')"
  echo "median throughput lost at concurrency $SAT_CONCURRENCY: ${SAT_LOSS}% (gate <= ${SAT_GATE_PERCENT}%)"
  awk -v l="$SAT_LOSS" -v g="$SAT_GATE_PERCENT" 'BEGIN { exit !(l <= g) }' \
    || SAT_FAILED="record mode lowers throughput at concurrency $SAT_CONCURRENCY by ${SAT_LOSS}%"
fi
if [ -n "${CPU_GATE_US:-}" ]; then
  # The median of the paired differences of each round: a machine that
  # drifts during the run moves both modes of a round alike.
  CPU_ADDED="$(for round in $(seq 1 "$ROUNDS"); do
    jq -s '.[1].cpu_us - .[0].cpu_us' "$WORK/off-$round.json" "$WORK/record-$round.json"
  done | sort -n | awk '{ v[NR] = $1 } END { print v[int(NR / 2) + 1] }')"
  echo "median CPU added by record mode: ${CPU_ADDED} us per request (gate <= ${CPU_GATE_US} us)"
  (( CPU_ADDED <= CPU_GATE_US )) || fail "record mode adds ${CPU_ADDED} us of CPU per request"
else
  jq -n -e --argjson added "$ADDED" --argjson target "$TARGET_PERCENT" '$added <= $target' \
    >/dev/null || fail "record mode adds ${ADDED}% to p99 latency"
fi
[ -z "$SAT_FAILED" ] || fail "$SAT_FAILED"
echo "bench: record-mode overhead is within the target for $APP"
