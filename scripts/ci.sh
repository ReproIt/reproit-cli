#!/usr/bin/env bash
# Run every check of this repository: Rust, the four shims, the trace demo, and the size limits.
# It stops at the first failure. Needs rustup, Node.js 24 or later with npm, uv, the .NET 8 SDK,
# Postgres (initdb, pg_ctl), redis-server, and Docker (the MySQL, MongoDB, and broker live tests).
set -euo pipefail
cd "$(dirname "$0")/.."

dotnet="${DOTNET:-dotnet}"
if ! command -v "$dotnet" >/dev/null; then dotnet="$HOME/.dotnet/dotnet"; fi
step() { printf '\n== %s\n' "$*"; }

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

step "all checks passed"
