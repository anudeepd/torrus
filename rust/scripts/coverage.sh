#!/usr/bin/env bash
# Print per-line production coverage from the current cargo-llvm-cov profile.
#
# Run this after the instrumented test + e2e pass described in README.md.
# It uses LCOV because `llvm-cov report` counts each function instantiation
# separately, which reports a lower number than the source lines actually
# exercised across all binaries.
set -euo pipefail

cd "$(dirname "$0")/.."
eval "$(cargo llvm-cov show-env --sh)"
cargo llvm-cov report --lcov --ignore-filename-regex 'src/tests/' \
  --output-path target/production.lcov >/dev/null

awk -F'[:,]' '
  /^SF:/ { src = substr($0, 4) }
  /^DA:/ {
    total++
    if ($3 + 0 > 0) covered++
    else { missed++; printf "MISSED %s:%s\n", src, $2 > "/dev/stderr" }
  }
  END {
    printf "production lines: %d/%d (%.2f%%), missed %d\n", covered, total, (total ? 100 * covered / total : 0), missed
  }
' target/production.lcov
