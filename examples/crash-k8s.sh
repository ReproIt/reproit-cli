#!/usr/bin/env bash
# The Kubernetes crash test: an out-of-memory kill in a pod with an emptyDir
# journal gives a capture. Run it on a Linux host with Docker and kind:
#
#   examples/crash-k8s.sh todo-axum|todo-express
#
# It builds the image, loads it into the kind cluster CLUSTER (default
# reproit-step10), starts the backing services and the app, sends the
# allocation past the 256 MiB limit, and waits for the capture in MinIO.
set -euo pipefail

APP="${1:?usage: crash-k8s.sh todo-axum|todo-express}"
SERVICE="${APP#todo-}"
case "$SERVICE" in
  axum) COMMAND='["todo-axum"]' ;;
  express) COMMAND='["node", "src/server.ts"]' ;;
  *) echo "unknown app $APP" >&2; exit 2 ;;
esac
EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
CLUSTER="${CLUSTER:-reproit-step10}"
KIND="${KIND:-kind}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-k8s.XXXXXX")"
export KUBECONFIG="$WORK/kubeconfig"
REVISION="$(cat "$ROOT/.reproit-revision" 2>/dev/null || git -C "$ROOT" rev-parse HEAD)"
REPROIT="$ROOT/target/release/reproit"
# shellcheck source=/dev/null
source "$EXAMPLES/test-key.sh"

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; kubectl describe pod "todo-$SERVICE" | tail -20 >&2 || true; exit 1; }
cleanup() {
  kubectl delete pod "todo-$SERVICE" --wait=false >/dev/null 2>&1 || true
  [ -n "${FORWARD:-}" ] && kill "$FORWARD" 2>/dev/null
  restore_configs
  rm -rf "${WORK:?}"
}
trap cleanup EXIT

"$KIND" get kubeconfig --name "$CLUSTER" > "$KUBECONFIG"
(cd "$ROOT" && cargo build -q --release -p reproit-cli)
# The image holds this config, and the CLI reads a copy of it.
seal_config "$EXAMPLES/crash/reproit-$SERVICE.toml"
REPROIT_REVISION="$REVISION" docker compose -f "$EXAMPLES/crash/compose.yml" build -q "$SERVICE"
"$KIND" load docker-image --name "$CLUSTER" "reproit-crash-$SERVICE:latest" >/dev/null
kubectl apply -f "$EXAMPLES/crash/k8s.yaml" >/dev/null
kubectl wait --for=condition=Ready pod/postgres pod/redis pod/minio pod/mailpit --timeout=600s >/dev/null

# The sink: MinIO through a port forward, read with the reproit CLI.
kubectl port-forward pod/minio 0:9090 > "$WORK/forward.log" 2>&1 &
FORWARD=$!
for _ in $(seq 1 50); do grep -q "Forwarding from" "$WORK/forward.log" && break; sleep 0.2; done
PORT="$(sed -n 's/.*127.0.0.1:\([0-9]*\) ->.*/\1/p' "$WORK/forward.log" | head -1)"
export AWS_ACCESS_KEY_ID=todo-access AWS_SECRET_ACCESS_KEY=todo-secret-key AWS_REGION=us-east-1
# S3Mock starts after its pod is ready, so retry until it answers.
for _ in $(seq 1 120); do
  status="$(curl -s -o /dev/null -w "%{http_code}" --aws-sigv4 "aws:amz:us-east-1:s3" \
    --user "todo-access:todo-secret-key" -X PUT "http://127.0.0.1:$PORT/captures" || true)"
  [ "$status" = 200 ] || [ "$status" = 409 ] && break
  sleep 0.5
done
mkdir -p "$WORK/project"
sed "s|http://minio:9000|http://127.0.0.1:$PORT|" "$EXAMPLES/crash/reproit-$SERVICE.toml" \
  > "$WORK/project/reproit.toml"
list() { (cd "$WORK/project" && "$REPROIT" bugs --captures --json); }

kubectl delete pod "todo-$SERVICE" --ignore-not-found >/dev/null
sed -e "s/APP/$SERVICE/g" -e "s/__REVISION__/$REVISION/" -e "s|__COMMAND__|$COMMAND|" \
  -e "s/__REDACT_KEY__/$REPROIT_REDACT_KEY/" "$EXAMPLES/crash/k8s-app.yaml" | kubectl apply -f - >/dev/null
kubectl wait --for=condition=Ready "pod/todo-$SERVICE" --timeout=600s >/dev/null
before="$(list | jq '[.[] | select(.route == "GET /crash/memory")] | length')"
SENT="$(date +%s)"
kubectl run "curl-$SERVICE" --rm -i --restart=Never --image=curlimages/curl:8.11.1 --quiet -- \
  curl -s -m 60 "http://$(kubectl get pod "todo-$SERVICE" -o jsonpath='{.status.podIP}'):8080/crash/memory" \
  >/dev/null 2>&1 || true
for _ in $(seq 1 120); do
  reason="$(kubectl get pod "todo-$SERVICE" -o jsonpath='{.status.containerStatuses[0].lastState.terminated.reason}')"
  code="$(kubectl get pod "todo-$SERVICE" -o jsonpath='{.status.containerStatuses[0].lastState.terminated.exitCode}')"
  [ -n "$reason" ] && break
  sleep 0.5
done
# Kubernetes in kind does not always see the cgroup OOM event, so the reason
# can be Error. The kernel log is the proof that the kernel killed the app.
[ "$code" = 137 ] || fail "the container did not end by SIGKILL (${reason:-none}, exit ${code:-none})"
KILLED="$(journalctl -k --no-pager --since "@$SENT" |
  grep -E "Memory cgroup out of memory: Killed process [0-9]+ \((todo-axum|node)" | head -1)"
[ -n "$KILLED" ] || fail "no kernel out-of-memory kill of the app after the request"
pass "the kernel killed the app for memory (${KILLED##*: }) and the pod restarted with its emptyDir journal"
kubectl wait --for=condition=Ready "pod/todo-$SERVICE" --timeout=600s >/dev/null
for _ in $(seq 1 60); do
  after="$(list | jq '[.[] | select(.route == "GET /crash/memory")] | length')"
  [ "$after" -gt "$before" ] && break
  sleep 1
done
[ "$after" -gt "$before" ] || fail "no capture of GET /crash/memory after the OOM kill"
list | jq -r '[.[] | select(.route == "GET /crash/memory")] | sort_by(.captured_at_ms) | last | "\(.id) \(.error)"' \
  | sed 's/^/PASS capture: /'
echo "crash-k8s: passed for $APP"
