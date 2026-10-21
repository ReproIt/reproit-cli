#!/usr/bin/env bash
set -euo pipefail

# The Rust crates are checked from the workspace root by tools/test.sh. This
# script checks the SDK release tool and the language SDKs.
repository_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly repository_root
cd "$repository_root"

python3 tools/sdk-engine-release/test_release.py
uv run --project sdks/python --frozen pytest sdks/python/tests
(cd sdks/go && go test ./... && go vet ./...)
(cd sdks/node && npm test)
./tools/test-dotnet.sh
