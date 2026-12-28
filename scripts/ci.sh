#!/usr/bin/env bash
# Run the checks of this repository. With no argument it runs every part. It stops at the first
# failure. Usage: scripts/ci.sh [core|go|java]...
#   core  Rust, the Node.js, Python, and .NET SDKs, the trace demo, size limits, and versions.
#         Needs rustup, Node.js 24 or later with npm, uv, the .NET 8 SDK, Postgres (initdb,
#         pg_ctl), redis-server, and Docker (the MySQL, MongoDB, and broker live tests).
#   go    The Go SDK. Needs rustup, Go 1.27 or later, Postgres with psql, and Redis.
#   java  The Java SDK. Needs rustup, a JDK 17 in JAVA_HOME, Maven, Postgres, and
#         redis-server.
# The Go and Java end-to-end tests run target/debug/reproit, so each part builds it.
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$*"; }

core() {
  local dotnet="${DOTNET:-dotnet}"
  if ! command -v "$dotnet" >/dev/null; then dotnet="$HOME/.dotnet/dotnet"; fi

  step "rust: fmt, clippy, tests"
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  # The shim golden tests run target/debug/reproit.
  cargo build -p reproit-cli
  cargo test --workspace
  # The edge recorder is off by default, so the line above does not build its tests.
  cargo test -p reproit --features edge
  # The edge recorder must compile for Workers. Native builds do not use it.
  rustup target add wasm32-unknown-unknown
  cargo check -p reproit --target wasm32-unknown-unknown --features edge

  step "node: typecheck and tests"
  (cd sdk/node && npm ci --no-audit --no-fund && npm test)

  step "python: ruff, mypy --strict, pytest"
  (cd sdk/python && uv run ruff check . && uv run ruff format --check . && uv run mypy --strict &&
    uv run pytest -q)

  step ".NET: format, build with warnings as errors, tests"
  (cd sdk/dotnet && "$dotnet" format Reproit.sln --verify-no-changes &&
    "$dotnet" build Reproit.sln -warnaserror && "$dotnet" test Reproit.Tests)

  step "trace demo golden test"
  examples/multi-service/demo.sh

  step "size limits and version sync"
  scripts/loc.sh --check
  scripts/check-versions.sh
}

go_sdk() {
  step "go: format"
  local unformatted
  unformatted="$(gofmt -l sdk/go examples/go)"
  [ -z "$unformatted" ] || { echo "gofmt must format: $unformatted" >&2; return 1; }

  cargo build -p reproit-cli
  local module
  for module in sdk/go sdk/go/reproitgrpc sdk/go/reproitpgx sdk/go/reproitredis; do
    step "go: vet, staticcheck, and race tests of $module"
    (cd "$module" && go vet ./... && go run honnef.co/go/tools/cmd/staticcheck@v0.8.2 ./... &&
      go test -race -count=1 ./...)
  done
  step "go: end-to-end tests and the example"
  (cd sdk/go/e2e && go vet ./... && go test -count=1 ./...)
  (cd examples/go && go vet ./... && go build -o /dev/null ./...)
}

java_sdk() {
  cargo build -p reproit-cli
  step "java: build with warnings as errors, tests, and the example"
  # The example uses the SDK from the local Maven repository of this run.
  local repo="$PWD/target/m2"
  (cd sdk/java && mvn -B -ntp -Dmaven.repo.local="$repo" clean install)
  (cd examples/java && mvn -B -ntp -Dmaven.repo.local="$repo" clean package)
}

[ $# -gt 0 ] || set -- core go java
for part in "$@"; do
  case "$part" in
    core) core ;;
    go) go_sdk ;;
    java) java_sdk ;;
    *) echo "usage: scripts/ci.sh [core|go|java]..." >&2; exit 2 ;;
  esac
done
step "all checks passed: $*"
