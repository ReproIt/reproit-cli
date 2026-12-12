#!/usr/bin/env bash
# The cross-OS replay matrix, driven from a Mac. Each host records the planted
# bug and the OS bug of each app, every host gets all captures, every host
# replays them in strict and seeded replay on the code with the bugs and on
# the fixed code, and keeps the planted bugs that it recorded. Every host gets
# all kept checks and checks them on the fixed code. The table compares the
# verdicts.
#
#   examples/matrix.sh SYSTEM=HOST...
#   examples/matrix.sh macos=local linux=<host> windows=<host>
#
# SYSTEM is linux, macos, or windows. HOST local runs here. Any other HOST
# runs through the `on` tool (MATRIX_ON overrides it): a bash login shell on
# linux and macos, PowerShell 5.1 on windows.
#
# Environment:
#   MATRIX_UNIX_DIR   the work folder on a Linux or macOS host
#                     (default ~/agent-work/cross-os-matrix)
#   MATRIX_WIN_DIR    the work folder on Windows (default C:\agent-work\cross-os-matrix)
#   MATRIX_SETUP_LINUX, MATRIX_SETUP_MACOS, MATRIX_SETUP_WINDOWS
#                     commands that run before each step on a host of that
#                     system, such as PATH and CARGO_TARGET_DIR (bash, or
#                     PowerShell for windows)
#   MATRIX_WORK       the local folder for keys, captures, and results
#                     (default: a new temporary folder)
#   MATRIX_APPS       the apps: todo-axum, bench-fastify, todo-fastapi
#                     (default "todo-axum bench-fastify todo-fastapi")
#
# Each host needs Docker, Rust, and Node.js, and uv for todo-fastapi. The
# table exits with 1 when a cell fails. The keys of the run are removed at the end.
set -euo pipefail

EXAMPLES="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$EXAMPLES/.." && pwd)"
ON="${MATRIX_ON:-on}"
UNIX_DIR="${MATRIX_UNIX_DIR:-~/agent-work/cross-os-matrix}"
WIN_DIR="${MATRIX_WIN_DIR:-C:\\agent-work\\cross-os-matrix}"
APPS="${MATRIX_APPS:-todo-axum bench-fastify todo-fastapi}"
WORK="${MATRIX_WORK:-$(mktemp -d "${TMPDIR:-/tmp}/reproit-matrix.XXXXXX")}"
REVISION="$(git -C "$ROOT" rev-parse HEAD)"

# The hosts by system, in plain variables: the bash of macOS has no maps.
# host() reads them by name.
# shellcheck disable=SC2034
HOST_linux="" HOST_macos="" HOST_windows="" SYSTEMS=()
for pair in "$@"; do
  system="${pair%%=*}"
  case "$system" in linux | macos | windows) ;; *) echo "unknown system in '$pair'" >&2; exit 2 ;; esac
  [ -n "${pair#*=}" ] && [ "$pair" != "$system" ] || { echo "no host in '$pair'" >&2; exit 2; }
  printf -v "HOST_$system" "%s" "${pair#*=}"
  SYSTEMS+=("$system")
done
host() { local name="HOST_$1"; echo "${!name}"; }
[ "${#SYSTEMS[@]}" -gt 0 ] || { echo "usage: matrix.sh SYSTEM=HOST... (for example macos=local)" >&2; exit 2; }

mkdir -p "$WORK/captures" "$WORK/kept" "$WORK/results"
cleanup() {
  rm -f "${WORK:?}/keys.json"
  local system
  for system in "${SYSTEMS[@]}"; do
    [ "$(host "$system")" = local ] && continue
    remote "$system" "$(remove_keys "$system")" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

setup_of() {
  case "$1" in
    linux) echo "${MATRIX_SETUP_LINUX:-}" ;;
    macos) echo "${MATRIX_SETUP_MACOS:-}" ;;
    windows) echo "${MATRIX_SETUP_WINDOWS:-}" ;;
  esac
}

remove_keys() {
  if [ "$1" = windows ]; then
    echo "Remove-Item -Force -ErrorAction SilentlyContinue '$WIN_DIR\\matrix\\keys.json'"
  else
    echo "rm -f $UNIX_DIR/matrix/keys.json"
  fi
}

# remote SYSTEM COMMAND: runs a command on the host of SYSTEM.
remote() {
  "$ON" "$(host "$1")" "$2"
}

# matrix SYSTEM ARGS...: runs matrix.mjs on the host of SYSTEM, in its copy
# of the repository. Paths in ARGS are relative to that copy.
matrix() {
  local system="$1"
  shift
  if [ "$(host "$system")" = local ]; then
    # The Mac runs other work, so the local steps run at a low priority.
    (cd "$ROOT" && eval "$(setup_of "$system")" && taskpolicy -b nice -n 10 node examples/matrix.mjs "$@")
  elif [ "$system" = windows ]; then
    remote "$system" "$(setup_of windows)
Set-Location '$WIN_DIR\\src'; node examples/matrix.mjs $*; exit \$LASTEXITCODE"
  else
    remote "$system" "$(setup_of "$system")
cd $UNIX_DIR/src && node examples/matrix.mjs $*"
  fi
}

# The matrix folder of a host, as matrix.mjs sees it from the repository copy.
folder() {
  if [ "$(host "$1")" = local ]; then echo "$WORK"; else echo "../matrix"; fi
}

# send SYSTEM LOCAL_DIR NAME: copies LOCAL_DIR to the host's matrix folder
# (or the copy of the repository for NAME src) as NAME.
send() {
  local system="$1" from="$2" name="$3"
  if [ "$system" = windows ]; then
    local parent="$WIN_DIR"
    [ "$name" = src ] || parent="$WIN_DIR\\matrix"
    local stage="$WORK/stage/$name"
    rm -rf "${stage:?}"
    mkdir -p "$stage"
    COPYFILE_DISABLE=1 tar c --no-xattrs -C "$from" . | tar x -C "$stage"
    # Old captures must go. The source copy stays, with its build output.
    [ "$name" = src ] ||
      remote "$system" "Remove-Item -Recurse -Force -ErrorAction SilentlyContinue '$parent\\$name'"
    "$ON" "$(host "$system")" push "$stage" "$parent"
  else
    local to="$UNIX_DIR/matrix/$name"
    local clear=""
    [ "$name" = src ] && to="$UNIX_DIR/src"
    case "$name" in all | kept-all) clear="rm -rf $to && " ;; esac
    COPYFILE_DISABLE=1 tar c --no-xattrs -C "$from" . | remote "$system" "${clear}mkdir -p $to && tar x -C $to"
  fi
}

copy_source() {
  local system="$1" stage="$WORK/stage/src-tree"
  rm -rf "${stage:?}"
  mkdir -p "$stage"
  # The copy has no git, so the revision comes from REPROIT_REVISION.
  COPYFILE_DISABLE=1 tar c --no-xattrs --exclude=./target --exclude=node_modules --exclude=.git \
    --exclude=.venv --exclude=.reproit -C "$ROOT" . | tar x -C "$stage"
  send "$system" "$stage" src
  mkdir -p "$WORK/stage/keys"
  cp "$WORK/keys.json" "$WORK/stage/keys/keys.json"
  if [ "$system" = windows ]; then
    "$ON" "$(host "$system")" push "$WORK/stage/keys/keys.json" "$WIN_DIR\\matrix"
  else
    send "$system" "$WORK/stage/keys" .
  fi
}

# fetch SYSTEM NAME: copies the folder NAME (captures or kept) of the host's
# matrix folder to $WORK/NAME.
fetch() {
  local system="$1" name="$2"
  if [ "$(host "$system")" = local ]; then
    return 0
  elif [ "$system" = windows ]; then
    # `on` cannot pull from Windows, so the archive comes back as base64 text.
    remote "$system" "Set-Location '$WIN_DIR\\matrix'; tar -czf $name.tgz $name; \
[Convert]::ToBase64String([IO.File]::ReadAllBytes((Resolve-Path $name.tgz)))" |
      tr -d '\r\n' | base64 -d | tar xz -C "$WORK"
  else
    remote "$system" "tar c -C $UNIX_DIR/matrix $name" | tar x -C "$WORK"
  fi
}

# clear_old SYSTEM NAME: removes the folder NAME (captures or kept) of an earlier
# run from the host's matrix folder. A capture of an earlier run has the keys
# of that run, so no host of this run can open it.
clear_old() {
  if [ "$1" = windows ]; then
    remote "$1" "Remove-Item -Recurse -Force -ErrorAction SilentlyContinue '$WIN_DIR\\matrix\\$2'"
  else
    remote "$1" "rm -rf $UNIX_DIR/matrix/$2"
  fi
}

echo "matrix: work folder $WORK, revision $REVISION"
(cd "$ROOT" && taskpolicy -b nice -n 10 cargo build -q -p reproit-cli)
(cd "$ROOT" && node examples/matrix.mjs keys "$WORK/keys.json")

# 1. Copy the source and the keys, then record on each host at the same time.
pids=()
for system in "${SYSTEMS[@]}"; do
  (
    if [ "$(host "$system")" != local ]; then
      copy_source "$system"
      clear_old "$system" captures
    fi
    for app in $APPS; do
      matrix "$system" record "$app" --keys "$(folder "$system")/keys.json" \
        --out "$(folder "$system")/captures" --revision "$REVISION"
    done
  ) > "$WORK/results/record-$system.log" 2>&1 &
  pids+=("$!")
done
failed=0
for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
for system in "${SYSTEMS[@]}"; do
  echo "--- record on $system"
  tail -n 5 "$WORK/results/record-$system.log"
done
[ "$failed" = 0 ] || { echo "FAIL a record step failed, see $WORK/results" >&2; exit 1; }

# 2. Collect all captures, and give every host all of them.
for system in "${SYSTEMS[@]}"; do fetch "$system" captures; done
for system in "${SYSTEMS[@]}"; do
  [ "$(host "$system")" = local ] || send "$system" "$WORK/captures" all
done

# 3. Replay on each host at the same time, on the code with the bugs and on
# the fixed code, and keep the planted bugs of the host. Each host prints one
# JSON line a cell.
pids=()
for system in "${SYSTEMS[@]}"; do
  (
    all="$(folder "$system")/all"
    [ "$(host "$system")" = local ] && all="$WORK/captures"
    [ "$(host "$system")" = local ] || clear_old "$system" kept
    matrix "$system" replay "$all" --keys "$(folder "$system")/keys.json" \
      --kept "$(folder "$system")/kept"
  ) > "$WORK/results/replay-$system.jsonl" 2> "$WORK/results/replay-$system.log" &
  pids+=("$!")
done
for pid in "${pids[@]}"; do wait "$pid" || echo "a replay step failed, see $WORK/results" >&2; done

# 4. Collect all kept checks, and give every host all of them.
for system in "${SYSTEMS[@]}"; do fetch "$system" kept || echo "no kept checks from $system" >&2; done
for system in "${SYSTEMS[@]}"; do
  [ "$(host "$system")" = local ] || send "$system" "$WORK/kept" kept-all
done

# 5. Check the kept checks on each host at the same time, on the fixed code.
pids=()
for system in "${SYSTEMS[@]}"; do
  all="$(folder "$system")/kept-all"
  [ "$(host "$system")" = local ] && all="$WORK/kept"
  matrix "$system" check "$all" --keys "$(folder "$system")/keys.json" \
    > "$WORK/results/check-$system.jsonl" 2> "$WORK/results/check-$system.log" &
  pids+=("$!")
done
for pid in "${pids[@]}"; do wait "$pid" || echo "a check step failed, see $WORK/results" >&2; done

# 6. The table.
(cd "$ROOT" && node examples/matrix.mjs table "$WORK"/results/replay-*.jsonl \
  "$WORK"/results/check-*.jsonl)
