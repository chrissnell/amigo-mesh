#!/usr/bin/env bash
# Usage: simulate.sh mixed|long VERSIONS
# Runs the test program crates/amigo-sim/tests/NAME/main.rs. It reads:
#   AMIGO_SEEDS   how many seeds to run, starting from the first
#   AMIGO_STOCK   the stock versions to run with: `current`, or `current,previous`
set -euo pipefail
name=$1
directory=crates/amigo-sim/tests/$name

if [[ ! -f $directory/main.rs ]]; then
    if [[ -n $(find "$directory" -name '*.rs' 2>/dev/null) || -f $directory.rs ]]; then
        echo "error: there are $name simulations, but no $directory/main.rs to run them" >&2
        exit 1
    fi
    tools/nothing-to-run.sh "$name simulations" "no $directory/main.rs"
    exit
fi

echo "$name simulations: $SEEDS seeds, stock $2"
AMIGO_SEEDS=$SEEDS AMIGO_STOCK=$2 cargo nextest run --locked --release \
    -p amigo-sim --all-features --test "$name" --retries 0 --no-tests fail
