#!/usr/bin/env bash
set -euo pipefail

repository_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly repository_root
cd "$repository_root"

if [[ -z "${REPROIT_TEST_OCI_IMAGE:-}" ]]; then
    echo "REPROIT_TEST_OCI_IMAGE must contain an immutable OCI image." >&2
    exit 2
fi
if [[ -z "${REPROIT_TEST_KUBERNETES_IMAGE:-}" ]]; then
    echo "REPROIT_TEST_KUBERNETES_IMAGE must contain an immutable Kubernetes image." >&2
    exit 2
fi

cargo test --locked --test oci_adapter
cargo test --locked --test kubernetes_adapter
