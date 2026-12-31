#!/usr/bin/env bash
# Runs every target in fuzz/src/bin/ for FUZZ_SECONDS each.
set -euo pipefail
found=0
for file in fuzz/src/bin/*.rs; do
    [[ -f $file ]] || continue
    found=1
    target=$(basename "$file" .rs)
    echo "fuzz: $target for $FUZZ_SECONDS s"
    cargo fuzz run "$target" -- -max_total_time="$FUZZ_SECONDS"
done
[[ $found -eq 1 ]] || tools/nothing-to-run.sh fuzz 'no targets in fuzz/src/bin/'
