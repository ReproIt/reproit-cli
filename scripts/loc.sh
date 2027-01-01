#!/usr/bin/env bash
# Print the LOC table: physical lines (wc -l) of .rs, .ts, .py, .cs, .go, and .java files,
# production versus tests, per component. Examples, fixtures, build output, and dependencies are
# not counted.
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
go_all="$(count sdk/go -name '*.go')"
# The tests, the fake engine that they share, and the end-to-end apps.
go_tests=$(($(count sdk/go -name '*_test.go' -not -path 'sdk/go/e2e/*') +
  $(count sdk/go/e2e -name '*.go') + $(count sdk/go/internal/fakeengine -name '*.go')))
row "sdk/go" "$((go_all - go_tests))" "$go_tests"
row "sdk/java" "$(count sdk/java/src/main -name '*.java')" "$(count sdk/java/src/test -name '*.java')"
row "scripts" "$(count scripts -name '*.py' -o -name '*.rs' -o -name '*.ts')" 0
echo "| **Total** | **$prod_total** | **$test_total** | **$((prod_total + test_total))** |"

# --check limits: production at most 68,750, tests at most 58,400, total at most 127,150.
# No counted source file may exceed 500 lines.
[ "${1:-}" = --check ] || exit 0
status=0
if ((prod_total > 68750 || test_total > 58400 || prod_total + test_total > 127150)); then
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
  -o -type f \( -name '*.rs' -o -name '*.ts' -o -name '*.py' -o -name '*.cs' \
  -o -name '*.go' -o -name '*.java' \) -print0)
exit "$status"
