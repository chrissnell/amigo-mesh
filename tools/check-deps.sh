#!/usr/bin/env bash
# Which crate may depend on which. The whole tree is searched, with all features on.
# This is not in deny.toml because cargo-deny matches exact names, not `esp-*`.
set -euo pipefail
failed=0

# check CRATE ALLOWED FORBIDDEN: ALLOWED lists our crates it may use; FORBIDDEN is a pattern.
check() {
    local tree found
    tree=$(cargo tree --locked -p "$1" -e normal,build --target all --all-features --prefix none --format '{p}' |
        awk '{ print $1 }' | sort -u)
    found=$(
        grep -E '^amigo-' <<<"$tree" | grep -vxE "$1${2:+|$2}" || true
        grep -E "$3" <<<"$tree" || true
    )
    if [[ -n $found ]]; then
        echo "error: $1 must not depend on: ${found//$'\n'/ }" >&2
        failed=1
    fi
}

platform='^(embassy|esp)-|^(esp32|xtensa|riscv|tokio|smol|async-std)'
check amigo-proto '' "$platform"
check amigo-radio '' "$platform"
check amigo-core 'amigo-proto|amigo-radio' "$platform"
check amigo-sx126x 'amigo-radio' "$platform"
check amigo-pages '' "$platform"
check amigo-outbox 'amigo-pages' '^esp-'

[[ $failed -eq 0 ]] && echo "dependency directions: ok"
