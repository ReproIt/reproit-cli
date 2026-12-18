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

# --check: fail on the size limits. Production at most 19,701, tests at most 11,263, total at most
# 30,964, and no counted source file over 500 lines. The limits rose from 16,000, 8,500, and 24,500
# for the v0.1.0 fixes, the record hook in the four SDKs, the AI verification layer (response
# capture, sampled success, behavioral diff), tail-triggered trace capture, `--value` overrides,
# fault answers, and the Cloud flush long-poll. The pre-v0.1.0 cleanup brought them down to the
# totals it reached. The edge adapter (Workers and Vercel Edge: Node, Rust, replay runner, D1) raised them to 19,996, 11,155, and 31,151. Moving the edge copies of the capture types, redaction,
# and sealing into `reproit-capsule` lowered them to 19,566, 11,223, and 30,789, and retrying replay on port collision raised them to 19,595, 11,245, and 30,840. Windows support
# (the `cfg` paths of the CLI, and the split of the MinIO test into its own file) raised them to 19,701, 11,263, and 30,964. Each line added needs its code.
[ "${1:-}" = --check ] || exit 0
status=0
if ((prod_total > 19701 || test_total > 11263 || prod_total + test_total > 30964)); then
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
