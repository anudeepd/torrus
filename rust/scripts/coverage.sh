#!/usr/bin/env bash
# Print per-line and per-branch production coverage from the current
# cargo-llvm-cov profile.
#
# Run this after the instrumented test + e2e pass described in README.md.
# It uses LCOV because `llvm-cov report` counts each function instantiation
# separately, which reports lower numbers than the source lines and branches
# actually exercised across all binaries.
set -euo pipefail

cd "$(dirname "$0")/.."
eval "$(cargo llvm-cov show-env --sh)"
cargo llvm-cov report --lcov --ignore-filename-regex 'src/tests/' \
  --output-path target/production.lcov >/dev/null

awk -F'[:,]' '
  /^SF:/ { src = substr($0, 4) }
  /^DA:/ {
    lines++
    if ($3 + 0 > 0) line_hit++
    else { line_miss++; printf "MISSED LINE %s:%s\n", src, $2 > "/dev/stderr" }
  }
  /^BRDA:/ {
    branches++
    if ($5 + 0 > 0) branch_hit++
    else { branch_miss++; printf "MISSED BRANCH %s:%s\n", src, $2 > "/dev/stderr" }
  }
  END {
    printf "production lines: %d/%d (%.2f%%), missed %d\n", line_hit, lines, (lines ? 100 * line_hit / lines : 0), line_miss
    printf "production branches: %d/%d (%.2f%%), missed %d\n", branch_hit, branches, (branches ? 100 * branch_hit / branches : 0), branch_miss
  }
' target/production.lcov
