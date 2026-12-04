#!/usr/bin/env bash
# The README quickstart test: it runs the shell blocks of the "Quickstart"
# section of README.md as written, in order, in one shell.
#
# 1. Copy the repository (tracked and new files) to a temporary directory and
#    commit it there: the quickstart edits the source, and the SDK names the
#    git commit in each capture. examples/quickstart comes from the last
#    commit, so a quickstart already run in this checkout (the bug fixed,
#    keys in reproit.toml, kept checks) does not change the output.
# 2. Build the CLI in the copy and put `reproit` on PATH, as Install does.
# 3. Read the blocks between `<!-- quickstart -->` and `<!-- /quickstart -->`.
#    A `<!-- quickstart-expect WORD -->` line after a block means the output
#    of that block must have WORD (`still_fails` or `fixed`).
# 4. Run the blocks with `set -euo pipefail`, so the test fails when a step
#    fails, also the final `reproit check`.
# 5. Put the planted bug back and run the blocks again in the same copy, as a
#    user who runs the quickstart twice. The second init must keep the keys
#    and every file that it wrote.
#
# Needs Docker, curl 7.82 or later, perl, and GNU timeout. The quickstart uses
# the compose project reproit-quickstart and port 8080: the test stops when
# either is in use, and never stops a container that it did not start.
#
# Usage: examples/quickstart-test.sh
set -euo pipefail

EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/reproit-quickstart.XXXXXX")"
COPY="$WORK/repo"
COMPOSE="$COPY/examples/quickstart/compose.yml"
RUN_LIMIT_S="${RUN_LIMIT_S:-2400}"
STARTED_DB=""

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }

cleanup() {
  # A failed block can leave the app running. Stop only the one in the copy.
  local pid
  for pid in $(pgrep -f 'target/debug/quickstart' || true); do
    if [ "$(readlink "/proc/$pid/cwd" 2>/dev/null)" = "$COPY/examples/quickstart" ]; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  if [ -n "$STARTED_DB" ]; then
    timeout 120 docker compose -f "$COMPOSE" down -v --timeout 5 >/dev/null 2>&1 || true
  fi
  rm -rf "${WORK:?}"
}
trap cleanup EXIT

# --- Preconditions -------------------------------------------------------------
for tool in docker curl perl timeout git; do
  command -v "$tool" >/dev/null || fail "$tool is not installed"
done
if [ -n "$(docker compose -p reproit-quickstart ps -q)" ]; then
  fail "the compose project reproit-quickstart runs already: stop it first"
fi
if (exec 3<>/dev/tcp/127.0.0.1/8080) 2>/dev/null; then
  fail "port 8080 is in use: the quickstart app listens there"
fi

# --- 1. A committed copy of the repository ----------------------------------------
mkdir -p "$COPY"
(cd "$ROOT" && git ls-files -z --cached --others --exclude-standard \
  | while IFS= read -r -d '' file; do [ -e "$file" ] && printf '%s\0' "$file"; done \
  | tar --null -T - -cf -) | tar -C "$COPY" -xf -
rm -rf "${COPY:?}/examples/quickstart"
git -C "$ROOT" archive HEAD examples/quickstart | tar -C "$COPY" -xf -
git -C "$COPY" init -q
git -C "$COPY" add -A
git -C "$COPY" -c user.name=quickstart-test -c user.email=quickstart-test@example.test \
  commit -qm "quickstart test"
pass "copied the repository to $COPY"

# --- 2. The reproit command ------------------------------------------------------
# The app config starts ../../target/debug/quickstart, so build in the copy.
unset CARGO_TARGET_DIR
(cd "$COPY" && cargo build -q -p reproit-cli)
export PATH="$COPY/target/debug:$PATH"
pass "built $(reproit --version)"

# --- 3. The quickstart blocks of the README -----------------------------------------
# Each block is printed after a marker line, so its output can be found again.
awk '
  /^<!-- quickstart -->$/ { inside = 1; next }
  /^<!-- \/quickstart -->$/ { inside = 0; next }
  !inside { next }
  /^```sh$/ { block += 1; code = 1; printf "echo \"@@quickstart block %d@@\"\n", block; next }
  /^```$/ { code = 0; next }
  code { print }
' "$COPY/README.md" > "$WORK/run.sh"
awk '
  /^<!-- quickstart -->$/ { inside = 1; next }
  /^<!-- \/quickstart -->$/ { inside = 0; next }
  inside && /^```sh$/ { block += 1 }
  inside && /^<!-- quickstart-expect [a-z_]+ -->$/ { print block, $3 }
' "$COPY/README.md" > "$WORK/expect.txt"
blocks="$(grep -c '^echo "@@quickstart block' "$WORK/run.sh" || true)"
[ "$blocks" -ge 1 ] || fail "README.md has no quickstart blocks"
grep -q ' still_fails$' "$WORK/expect.txt" || fail "the quickstart expects no still_fails"
grep -q ' fixed$' "$WORK/expect.txt" || fail "the quickstart expects no fixed"
printf 'echo "@@quickstart done@@"\n' >> "$WORK/run.sh"
pass "read $blocks blocks and $(wc -l < "$WORK/expect.txt" | tr -d ' ') expected verdicts"

# --- 4. Run them twice in the same copy ----------------------------------------------
# The output of one block: the lines after its marker, up to the next marker.
block_output() {
  awk -v want="@@quickstart block $1@@" '
    /^@@quickstart (block [0-9]+|done)@@$/ { on = ($0 == want); next }
    on { print }
  ' "$WORK/run.log"
}
run_blocks() {
  STARTED_DB=1
  set +e
  (cd "$COPY" && timeout "$RUN_LIMIT_S" bash -euo pipefail "$WORK/run.sh") 2>&1 \
    | tee "$WORK/run.log"
  status="${PIPESTATUS[0]}"
  set -e
  [ "$status" = 0 ] || fail "run $1: the quickstart stopped with exit code $status"
  grep -q '^@@quickstart done@@$' "$WORK/run.log" || fail "run $1: the quickstart did not end"
  while read -r block word; do
    block_output "$block" | grep -qw -- "$word" \
      || fail "run $1: block $block printed no $word"
    pass "run $1: block $block printed $word"
  done < "$WORK/expect.txt"
}
# The files that init writes or edits. A second init must keep them byte for byte.
init_files() {
  (cd "$COPY" && git ls-files -z --cached --others --exclude-standard -- \
    Cargo.toml examples/quickstart ':!examples/quickstart/src/main.rs' \
    ':!examples/quickstart/reproit' \
    | xargs -0 sha256sum)
}

run_blocks 1
init_files > "$WORK/init-files.txt"
# Trial 15 ran the quickstart again in the same clone, and the second init
# printed no private key. Put the planted bug back and run it again.
git -C "$COPY" checkout -q -- examples/quickstart/src/main.rs
run_blocks 2
init_files | diff "$WORK/init-files.txt" - || fail "the second init changed a file"
pass "the second run kept the keys and every file that init wrote"
pass "the README quickstart ran twice as written, and reproit check passed"
