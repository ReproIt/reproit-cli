#!/usr/bin/env bash
# Print the LOC table: physical lines (wc -l) of .rs, .ts, .py, and .cs files, production versus
# tests, per component. Examples, build output, and dependencies are not counted.
set -euo pipefail
cd "$(dirname "$0")/.."

count() { # dir, find predicates...
  local dir="$1"
  shift
  [ -d "$dir" ] || { echo 0; return; }
  find "$dir" \( -name node_modules -o -name dist -o -name target -o -name .venv -o -name bin \
    -o -name obj -o -name examples -o -name fixtures -o -name __pycache__ \) -prune -o -type f \( "$@" \) -print0 |
    xargs -0 cat 2>/dev/null | wc -l | tr -d ' '
}

rs=(-name '*.rs')
row() { # name, prod, tests
  printf '| %s | %s | %s | %s |\n' "$1" "$2" "$3" "$(($2 + $3))"
  prod_total=$((prod_total + $2))
  test_total=$((test_total + $3))
}

prod_total=0
test_total=0
echo '| Component | Production | Tests | Total |'
echo '|---|---:|---:|---:|'
for crate in record capsule proxy engine cli; do
  row "crates/$crate" "$(count "crates/$crate/src" "${rs[@]}")" "$(count "crates/$crate/tests" "${rs[@]}")"
done
row "sdk/node" "$(count sdk/node/src -name '*.ts')" "$(count sdk/node/test -name '*.ts')"
row "sdk/python" "$(count sdk/python/src -name '*.py')" "$(count sdk/python/tests -name '*.py')"
row "sdk/rust" "$(count sdk/rust/src "${rs[@]}")" "$(count sdk/rust/tests "${rs[@]}")"
dotnet_prod=0
for project in sdk/dotnet/Reproit sdk/dotnet/Reproit.EfCore; do
  dotnet_prod=$((dotnet_prod + $(count "$project" -name '*.cs')))
done
row "sdk/dotnet" "$dotnet_prod" "$(count sdk/dotnet/Reproit.Tests -name '*.cs')"
row "scripts" "$(count scripts -name '*.py' -o -name '*.rs' -o -name '*.ts')" 0
echo "| **Total** | **$prod_total** | **$test_total** | **$((prod_total + test_total))** |"

# --check: fail on the size limits. Production at most 21,134, tests at most 13,123, total at most
# 34,257, and no counted source file over 500 lines. The limits rose from 16,000, 8,500, and 24,500
# for the v0.1.0 fixes, the record hook in the four SDKs, the AI verification layer (response
# capture, sampled success, behavioral diff), tail-triggered trace capture, `--value` overrides,
# fault answers, and the Cloud flush long-poll. The pre-v0.1.0 cleanup brought them down to the
# totals it reached. The edge adapter (Workers and Vercel Edge: Node, Rust, replay runner, D1) raised them to 19,996, 11,155, and 31,151. Moving the edge copies of the capture types, redaction,
# and sealing into `reproit-capsule` lowered them to 19,566, 11,223, and 30,789, and retrying replay on port collision raised them to 19,595, 11,245, and 30,840. Windows support
# (the `cfg` paths of the CLI, the MinIO test in its own file, portable kept paths, and Windows
# drive paths in `--service`) raised them to 19,731, 11,277, and 31,008. Retrying replay on a port
# collision that shows only after the readiness check raised them to 19,733, 11,277, and 31,010. The audit fixes (D1 to D10, each with a regression test)
# and the trims that came with them raised them to 19,841, 11,604, and 31,445. The nine v0.1.2 fixes (HTTP streaming, raw relay
# proxy headers, half-close, Postgres Sync status, claims redaction, async hook slots, the Node
# body cap, .NET claims, and trace host ports) raised them to 20,171, 11,849, and 32,020. Reading the Python test
# version from the SDK raised them to 20,171, 11,850, and 32,021. The rolling Cloud baseline
# (`check --from-cloud`, `--jobs`, `--answer`) raised them to 20,334, 12,123, and 32,457. The
# real-world validation fixes (mysql2 capability mask, answered BEGIN, unjudged verdicts, the
# diverged key on a crash, replay backend URLs, unused answer warnings) and the asyncio control
# connection of the Python SDK raised them to 20,739, 12,819, and 33,558. Retrying a trace replay
# on a port collision raised them to 20,756, 12,846, and 33,602. Postgres `numeric` and
# `timestamptz` answers, asyncpg statements prepared again for each op (SQLAlchemy), and reused
# BEGIN and ROLLBACK replies raised them to 20,977, 12,983, and 33,960. The container and TLS
# fixes (no SCRAM channel binding on the plaintext leg, Redis INFO as setup, a CA for a run
# without ca.key) raised them to 21,045, 13,039, and 34,084. node-redis 5 failing open and the
# Python control client backing off after a send timeout raised them to 21,053, 13,056, and
# 34,109. Dropping ops that are open after a forwarded stop signal (not crash captures) raised
# them to 21,072, 13,069, and 34,141. The Cloud cache quota on failed uploads and cache-only
# writes past a full upload queue raised them to 21,134, 13,121, and 34,255. Printing the keep and check output in the Rust crash
# test raised tests to 13,123 and the total to 34,257. Each
# line added needs its code.
[ "${1:-}" = --check ] || exit 0
status=0
if ((prod_total > 21134 || test_total > 13123 || prod_total + test_total > 34257)); then
  echo "over the LOC limits: production $prod_total, tests $test_total" >&2
  status=1
fi
while IFS= read -r -d '' file; do
  lines="$(wc -l <"$file" | tr -d ' ')"
  if ((lines > 500)); then
    echo "$file has $lines lines, over 500" >&2
    status=1
  fi
done < <(find crates sdk scripts \( -name node_modules -o -name dist -o -name target \
  -o -name .venv -o -name bin -o -name obj -o -name examples -o -name fixtures -o -name __pycache__ \) -prune \
  -o -type f \( -name '*.rs' -o -name '*.ts' -o -name '*.py' -o -name '*.cs' \) -print0)
exit "$status"
