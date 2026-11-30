#!/usr/bin/env bash
# Starts the storage emulators and runs the sink tests against them:
# s3 on MinIO, gcs on fake-gcs-server, and azure on Azurite. The emulators
# are reached by name through the shared edge proxy.
#
#   examples/sinks-test.sh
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

cd "$ROOT"
REPROIT_TEST_S3_ENDPOINT="$S3_ENDPOINT" \
  REPROIT_TEST_GCS_ENDPOINT="$GCS" STORAGE_EMULATOR_HOST="$GCS" \
  REPROIT_TEST_AZURE_ENDPOINT="$AZURE" AZURE_STORAGE_KEY="$AZURITE_KEY" \
  cargo test -p reproit-engine --test sinks -- --nocapture
