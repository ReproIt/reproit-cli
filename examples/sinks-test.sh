#!/usr/bin/env bash
# Starts the storage emulators and runs the sink tests against them:
# s3 on MinIO, gcs on fake-gcs-server, and azure on Azurite. The emulators
# are reached by name through the shared edge proxy.
#
#   examples/sinks-test.sh
#   examples/sinks-test.sh buckets    only make the buckets, for other tests
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SERVICES="$ROOT/examples/services"

"$SERVICES/dev" >/dev/null
eval "$("$SERVICES/dev" env)"
GCS=http://gcs.reproit.localhost
AZURE=http://azure.reproit.localhost/devstoreaccount1
# The public development key of Azurite. It is not a secret.
AZURITE_KEY="Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw=="

# Make the "captures" bucket or container in each emulator. A bucket that
# exists already gives 409, which is correct.
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }
check_made() {
  case "$2" in
    200 | 201 | 409) ;;
    *) echo "cannot make the $1 bucket: status $2" >&2; exit 1 ;;
  esac
}
check_made MinIO "$(code --aws-sigv4 "aws:amz:$AWS_REGION:s3" \
  --user "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" -X PUT "$S3_ENDPOINT/captures")"
check_made fake-gcs-server "$(code -X POST -H 'content-type: application/json' \
  --data '{"name":"captures"}' "$GCS/storage/v1/b?project=reproit")"

# Azurite checks the SharedKey signature, so sign the request here.
DATE="$(LC_ALL=C date -u '+%a, %d %b %Y %H:%M:%S GMT')"
TO_SIGN="PUT\n\n\n\n\n\n\n\n\n\n\n\nx-ms-date:$DATE\nx-ms-version:2021-08-06\n"
TO_SIGN+="/devstoreaccount1/devstoreaccount1/captures\nrestype:container"
HEX_KEY="$(printf '%s' "$AZURITE_KEY" | base64 -d | xxd -p -c 256)"
SIGNATURE="$(printf '%b' "$TO_SIGN" \
  | openssl dgst -sha256 -mac HMAC -macopt "hexkey:$HEX_KEY" -binary | base64)"
check_made Azurite "$(code -X PUT -H 'content-length: 0' -H "x-ms-date: $DATE" \
  -H 'x-ms-version: 2021-08-06' \
  -H "authorization: SharedKey devstoreaccount1:$SIGNATURE" \
  "$AZURE/captures?restype=container")"
[ "${1:-}" = buckets ] && exit 0

cd "$ROOT"
REPROIT_TEST_S3_ENDPOINT="$S3_ENDPOINT" \
  REPROIT_TEST_GCS_ENDPOINT="$GCS" STORAGE_EMULATOR_HOST="$GCS" \
  REPROIT_TEST_AZURE_ENDPOINT="$AZURE" AZURE_STORAGE_KEY="$AZURITE_KEY" \
  cargo test -p reproit-engine --test sinks -- --nocapture

# --- Replay from each sink ----------------------------------------------------
# todo-axum records into each sink. A segfault gives a capture at the
# next start, and `reproit check` reads it from the sink and replays it.
# Each capture is sealed to the public key of a new key pair, and the CLI
# opens it with the private key.
DIR="$ROOT/examples/todo-axum"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-sinks.XXXXXX")"
cp "$DIR/reproit.toml" "$WORK/reproit.toml"
APP_PID=""
cleanup() {
  [ -n "$APP_PID" ] && kill "$APP_PID" 2>/dev/null
  cp "$WORK/reproit.toml" "$DIR/reproit.toml"
  rm -rf "${WORK:?}"
}
trap cleanup EXIT
cargo build -q -p reproit-cli -p todo-axum
# shellcheck source=/dev/null
source "$ROOT/examples/test-key.sh"
new_key
export STORAGE_EMULATOR_HOST="$GCS" AZURE_STORAGE_KEY="$AZURITE_KEY" EXAMPLE_CRASH_ROUTES=1
PORT=18293

start() {
  (cd "$DIR" && exec "$ROOT/target/debug/todo-axum") >> "$WORK/app.log" 2>&1 &
  APP_PID=$!
  for _ in $(seq 1 100); do
    curl -s -o /dev/null "http://127.0.0.1:$PORT/health" && return 0
    sleep 0.1
  done
  echo "FAIL the app did not start: $(tail -3 "$WORK/app.log")" >&2
  exit 1
}

check_sink() { # name url endpoint: the url scheme selects the sink
  {
    sed '/^\[sink\]/,$d' "$WORK/reproit.toml"
    printf '[sink]\nurl = "%s"\n' "$2"
    printf 'public_key = "%s"\n' "$PUBLIC_KEY"
    [ -n "$3" ] && printf 'endpoint = "%s"\n' "$3"
    printf '\n'
    sed -n '/^\[compare\]/,$p' "$WORK/reproit.toml"
  } > "$DIR/reproit.toml"
  rm -rf "$DIR/.reproit/journal"
  PORT=$PORT start
  curl -s -m 10 -o /dev/null "http://127.0.0.1:$PORT/crash/segfault" || true
  wait "$APP_PID" 2>/dev/null || true
  PORT=$PORT start
  local id=""
  for _ in $(seq 1 50); do
    id="$(cd "$DIR" && "$ROOT/target/debug/reproit" bugs --captures --json |
      jq -r '[.[] | select(.route == "GET /crash/segfault")] | sort_by(.captured_at_ms) | last | .id // empty')"
    [ -n "$id" ] && break
    sleep 0.2
  done
  kill "$APP_PID"; wait "$APP_PID" 2>/dev/null || true; APP_PID=""
  [ -n "$id" ] || { echo "FAIL $1: no capture in the sink" >&2; exit 1; }
  if [ "$1" = dir ] && [ "$(head -c 21 "$2/captures/$id.json")" != "age-encryption.org/v1" ]; then
    echo "FAIL dir: $id is not sealed" >&2
    exit 1
  fi
  local verdict
  verdict="$(cd "$DIR" && "$ROOT/target/debug/reproit" check --json "$id" | jq -r '.[0].verdict')" || true
  [ "$verdict" = still_fails ] || { echo "FAIL $1: $id gave $verdict" >&2; exit 1; }
  (cd "$DIR" && "$ROOT/target/debug/reproit" remove "$id" >/dev/null)
  echo "PASS $1: capture $id stored in the sink sealed, opened with the private key, and replayed as still_fails"
}

check_sink s3 "s3://captures/sinks-$RANDOM" "$S3_ENDPOINT"
check_sink gcs "gs://captures/sinks-$RANDOM" "$GCS"
check_sink azure "azure://devstoreaccount1/captures/sinks-$RANDOM" "$AZURE"
check_sink dir "$WORK/dir-sink" ""
echo "sinks: all checks passed"
