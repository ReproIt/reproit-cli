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
    -o -name obj -o -name examples -o -name __pycache__ \) -prune -o -type f \( "$@" \) -print0 |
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
for crate in record proxy engine cli; do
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
