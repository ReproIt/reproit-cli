#!/usr/bin/env bash
# The CI release check. The job that `reproit init` writes runs the kept
# checks of an app in a GitHub Actions runner, emulated by act. A run of the
# app as kept must pass, and a run with a fix reverted must fail:
#
#   examples/ci-check.sh APP_DIR REVERT_PATCH
#
# APP_DIR is a project with kept checks in reproit/kept/ and a lockfile.
# REVERT_PATCH is a `git apply` patch that takes one fix out of the app.
#
# Environment:
#   REPROIT   the CLI that writes the job (default: target/release/reproit)
#   ACT       the act binary (default: act on PATH)
#   IMAGE     the runner image (default: catthehacker/ubuntu:act-latest)
#   NPM_CONFIG_REGISTRY  passed to the job, for a registry other than npm
#
# The hosted runner runs the job on its VM, where the Docker daemon sees the
# temporary folder of the job. act runs the job in a container that uses the
# Docker daemon of the host, so the script mounts /tmp at the same path, as
# the VM has it. Without that, seeded replay cannot reach its socket.
set -euo pipefail

APP="${1:?usage: ci-check.sh APP_DIR REVERT_PATCH}"
PATCH="$(cd "$(dirname "${2:?usage: ci-check.sh APP_DIR REVERT_PATCH}")" && pwd)/$(basename "$2")"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPROIT="${REPROIT:-$ROOT/target/release/reproit}"
ACT="${ACT:-act}"
IMAGE="${IMAGE:-catthehacker/ubuntu:act-latest}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-ci.XXXXXX")"
trap 'rm -rf "${WORK:?}"' EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# The app without its installed packages and local captures, in a new repository.
tar -C "$APP" -c --exclude node_modules --exclude .venv --exclude .reproit --exclude .env --exclude .git . |
  tar -C "$WORK" -x
cd "$WORK"
git init -q -b main
git -c user.name=ci -c user.email=ci@example.invalid commit -q --allow-empty -m "Empty"
# init writes the job. Its sink test can fail here, where the app's sink is not reachable.
"$REPROIT" init --yes --dir . > init.log 2>&1 || true
JOB=.github/workflows/reproit-check.yml
[ -f "$JOB" ] || fail "reproit init wrote no $JOB: $(cat init.log)"
rm init.log
git add -A
git -c user.name=ci -c user.email=ci@example.invalid commit -q -m "The app with its kept checks"

run_job() {
  local env=()
  [ -n "${NPM_CONFIG_REGISTRY:-}" ] && env=(--env "NPM_CONFIG_REGISTRY=$NPM_CONFIG_REGISTRY")
  "$ACT" push -W "$JOB" -P "ubuntu-latest=$IMAGE" "${env[@]}" \
    --container-options "-v /tmp:/tmp" > "$1" 2>&1
}

run_job "$WORK/kept.log" || fail "the job failed on the app as kept: $(grep -E '\| (FAIL|ok) ' "$WORK/kept.log")"
echo "ok: the job passes on the app as kept"
grep -E '\| (ok|FAIL) |checked' "$WORK/kept.log" | sed 's/^/    /'

git apply "$PATCH"
git -c user.name=ci -c user.email=ci@example.invalid commit -q -am "Revert a fix"
if run_job "$WORK/reverted.log"; then
  fail "the job passed with the fix reverted"
fi
grep -q '| FAIL ' "$WORK/reverted.log" || fail "the job failed with no failing check: $(tail -5 "$WORK/reverted.log")"
echo "ok: the job fails with the fix reverted"
grep -E '\| (ok|FAIL) |checked' "$WORK/reverted.log" | sed 's/^/    /'
