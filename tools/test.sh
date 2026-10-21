#!/usr/bin/env bash
set -euo pipefail

repository_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly repository_root
cd "$repository_root"

if find cli -type d \( -name vendor -o -name node_modules \) -print -quit | grep -q .; then
  echo "Vendored dependency directories are not allowed in the CLI." >&2
  exit 1
fi

if rg -n '^\[patch\.crates-io\]' --glob Cargo.toml .; then
  echo "Crates.io dependency patches are not allowed." >&2
  exit 1
fi

cli/tools/test-install.sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
python3 fuzzer/tools/verify-contracts.py
sdk/tools/test.sh
