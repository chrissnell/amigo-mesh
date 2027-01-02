#!/usr/bin/env bash
# Tests of the host workspace and the examples, without the simulations that simulate.sh runs.
# A failure is never retried: everything here must be repeatable.
set -euo pipefail

filter='all()'
for name in mixed long; do
    if [[ -f crates/amigo-sim/tests/$name/main.rs ]]; then
        filter+=" - (package(amigo-sim) & binary($name))"
    fi
done

# `esp32s3` in amigo-mesh builds only for the chip, so that crate runs without all features.
run() {
    local label=$1 status=0
    shift
    cargo nextest run "$@" --retries 0 --no-tests fail || status=$?
    # 4 is nextest's code for "no tests to run".
    if [[ $status -eq 4 ]]; then
        tools/nothing-to-run.sh "$label" 'no tests'
    elif [[ $status -ne 0 ]]; then
        exit "$status"
    fi
}
run 'tests' --locked --workspace --exclude amigo-mesh --all-features -E "$filter"
run 'tests of amigo-mesh' --locked -p amigo-mesh --features fake
run 'tests of the examples' --locked --manifest-path examples/Cargo.toml --workspace

cargo test --locked --workspace --exclude amigo-mesh --all-features --doc
cargo test --locked -p amigo-mesh --features fake --doc
