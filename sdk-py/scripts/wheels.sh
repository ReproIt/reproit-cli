#!/usr/bin/env bash
# Builds the reproit-sdk wheels in release mode and puts them in sdk-py/dist/.
# examples/registry/pypi.sh publishes them. Each wheel uses the stable ABI
# (abi3-py310), so one wheel for each platform serves Python 3.10 and later.
#
#   linux-arm64   manylinux2014 aarch64, on the DGX (maturin --zig)
#   linux-x64     manylinux2014 x86_64, on the DGX too: zig cross-compiles it
#   darwin-arm64  macOS arm64, on this Mac
#   win32-x64     Windows x86_64, in the Windows VM (it needs uv)
#
# zig links the Linux wheels against glibc 2.17, so they load on every
# manylinux2014 system, and one host builds both. The wheels have the build
# version of the npm packages and the crates: REPROIT_VERSION, or else
# sdk-ts/native/VERSION that sdk-ts/scripts/prebuild.sh writes. The wheel
# gets it in the form of PEP 440: 0.1.0-dev.N becomes 0.1.0.devN.
#
# Usage: sdk-py/scripts/wheels.sh [linux-arm64] [linux-x64] [darwin-arm64] [win32-x64]
#        (default: all four)
#        sdk-py/scripts/wheels.sh --pep440 VER   prints the PEP 440 form of VER
# Remote hosts are reached with `on`. Their files go in
# ~/agent-work/python-wheels/ (WHEELS_WORK can move it, and on Windows,
# WIN_DIR can). WIN_UV names the folder of uv in the VM when uv is not on its
# PATH. WHEELS_LINUX_HOST changes the Linux build host.
set -euo pipefail

SDK="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$(dirname "$SDK")"
DIST="$SDK/dist"
WORK="${WHEELS_WORK:-agent-work/python-wheels}"
LINUX_HOST="${WHEELS_LINUX_HOST:-dgx}"
MATURIN_RANGE='>=1.9.4,<2'

# The PEP 440 form of a build version. Only a release and a dev build have
# one, so other versions stop the build.
pep440() {
  if [[ "$1" =~ ^([0-9]+\.[0-9]+\.[0-9]+)(-dev\.([0-9]+))?$ ]]; then
    echo "${BASH_REMATCH[1]}${BASH_REMATCH[3]:+.dev${BASH_REMATCH[3]}}"
  else
    echo "wheels: $1 is not a version of the form 0.1.0 or 0.1.0-dev.N" >&2
    return 2
  fi
}

if [ "${1:-}" = --pep440 ]; then
  pep440 "${2:?usage: wheels.sh --pep440 VER}"
  exit
fi

VERSION="${REPROIT_VERSION:-}"
[ -n "$VERSION" ] || [ ! -f "$ROOT/sdk-ts/native/VERSION" ] \
  || VERSION="$(tr -d '[:space:]' <"$ROOT/sdk-ts/native/VERSION")"
[ -n "$VERSION" ] \
  || { echo "wheels: set REPROIT_VERSION, or run sdk-ts/scripts/prebuild.sh first" >&2; exit 2; }
PY_VERSION="$(pep440 "$VERSION")"
STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE:?}"' EXIT
export COPYFILE_DISABLE=1
HOSTS=("$@")
[ ${#HOSTS[@]} -gt 0 ] || HOSTS=(linux-arm64 linux-x64 darwin-arm64 win32-x64)

# The tracked and new files of the working tree, with the build version in
# pyproject.toml of the copy only.
SRC="$STAGE/src"
mkdir -p "$SRC"
(cd "$ROOT" && git ls-files -co --exclude-standard -z \
  | tar --no-mac-metadata --no-xattrs -cf - --null -T -) | tar -xf - -C "$SRC"
sed -i.orig "s/^version = \"[^\"]*\"$/version = \"$PY_VERSION\"/" "$SRC/sdk-py/pyproject.toml"
grep -q "^version = \"$PY_VERSION\"$" "$SRC/sdk-py/pyproject.toml" \
  || { echo "wheels: sdk-py/pyproject.toml has no version line" >&2; exit 1; }
rm -f "$SRC/sdk-py/pyproject.toml.orig"
echo "wheels: version $PY_VERSION (build $VERSION)"

# Both Linux targets in one run on LINUX_HOST, one after the other, because
# they share the target directory.
build_linux() {
  local targets=("$@")
  tar --no-mac-metadata --no-xattrs -cf - -C "$SRC" . \
    | on "$LINUX_HOST" "rm -rf ~/${WORK:?}/src ~/${WORK:?}/out && mkdir -p ~/$WORK/src \
      && tar -xf - -C ~/$WORK/src"
  on "$LINUX_HOST" - <<EOF
set -euo pipefail
W=~/$WORK
# A cargo home of its own: the build does not change the shared registry.
export PATH="\$HOME/.cargo/bin:\$HOME/.local/bin:\$PATH"
export CARGO_HOME="\$W/cargo-home" CARGO_TARGET_DIR="\$W/target"
mkdir -p "\$W/out"
cd "\$W/src/sdk-py"
for target in ${targets[*]}; do
  rustup target add "\$target" >/dev/null
  uvx --from "maturin[zig]$MATURIN_RANGE" maturin build --release --locked \
    --target "\$target" --zig --compatibility manylinux2014 --out "\$W/out"
done
EOF
  on "$LINUX_HOST" pull "~/$WORK/out" "$STAGE/linux"
  cp "$STAGE/linux/out/"*.whl "$DIST/"
}

build_mac() {
  (cd "$SRC/sdk-py" && CARGO_TARGET_DIR="$ROOT/target" \
    uvx --from "maturin$MATURIN_RANGE" maturin build --release --locked \
    --target aarch64-apple-darwin --out "$DIST")
}

#   on_win CMD: `on win CMD`. The guest sshd closes some connections before
#   login when other sessions are busy, and `on` then exits with 255. Only
#   that exit is tried again, as in sdk-ts/scripts/prebuild.sh.
on_win() {
  local status
  for _ in 1 2 3; do
    status=0
    on win "$@" || status=$?
    [ "$status" = 255 ] || return "$status"
    sleep 20
  done
  return 255
}

# `on` cannot pull from Windows, so each wheel comes back as base64 text, and
# its SHA-256 is compared.
build_win() {
  local dir="${WIN_DIR:-\$HOME\\agent-work\\python-wheels}" name want got
  on_win "Remove-Item -Recurse -Force $dir\\src,$dir\\out -ErrorAction SilentlyContinue; exit 0"
  on_win push "$SRC" "$dir"
  # PowerShell gives no exit code for a command it cannot find, so a missing
  # uvx must stop the build here, not leave it with no wheel and exit 0.
  on_win "cd $dir\\src\\sdk-py
    \$env:CARGO_TARGET_DIR=\"$dir\\target\"
    ${WIN_UV:+\$env:PATH = \"$WIN_UV;\" + \$env:PATH}
    if (-not (Get-Command uvx -ErrorAction SilentlyContinue)) {
      Write-Error 'uvx is not on PATH: install uv, or set WIN_UV to its folder'; exit 1 }
    uvx --from 'maturin$MATURIN_RANGE' maturin build --release --locked --out $dir\\out
    exit \$LASTEXITCODE"
  local names
  names="$(on_win "(Get-ChildItem $dir\\out\\*.whl).Name" | tr -d '\r')"
  [ -n "$names" ] || { echo "wheels: the Windows build made no wheel" >&2; return 1; }
  for name in $names; do
    on_win "[Convert]::ToBase64String([IO.File]::ReadAllBytes(\"$dir\\out\\$name\"))" \
      | tr -d '\r\n' | base64 -d >"$DIST/$name"
    want="$(on_win "(Get-FileHash \"$dir\\out\\$name\" -Algorithm SHA256).Hash" \
      | tr -d '\r\n' | tr 'A-F' 'a-f')"
    got="$(shasum -a 256 "$DIST/$name" | cut -d' ' -f1)"
    [ "$want" = "$got" ] || { echo "wheels: $name is corrupt" >&2; return 1; }
  done
}

mkdir -p "$DIST"
linux=()
for host in "${HOSTS[@]}"; do
  case "$host" in
    linux-arm64) linux+=(aarch64-unknown-linux-gnu) ;;
    linux-x64) linux+=(x86_64-unknown-linux-gnu) ;;
    darwin-arm64 | win32-x64) ;;
    *) echo "wheels: unknown platform $host" >&2; exit 2 ;;
  esac
done
pids=()
if [ ${#linux[@]} -gt 0 ]; then
  build_linux "${linux[@]}" >"$STAGE/linux.log" 2>&1 &
  pids+=("$!:linux")
fi
for host in "${HOSTS[@]}"; do
  case "$host" in
    darwin-arm64) build_mac >"$STAGE/mac.log" 2>&1 & pids+=("$!:mac") ;;
    win32-x64) build_win >"$STAGE/win.log" 2>&1 & pids+=("$!:win") ;;
  esac
done
failed=0
for entry in "${pids[@]}"; do
  if ! wait "${entry%%:*}"; then
    echo "wheels: ${entry##*:} failed:" >&2
    tail -n 40 "$STAGE/${entry##*:}.log" >&2
    failed=1
  fi
done
ls -l "$DIST"/reproit_sdk-"$PY_VERSION"-*.whl 2>/dev/null || true
exit "$failed"
