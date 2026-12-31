#!/usr/bin/env bash
# Usage: show-rust.sh TOOLCHAIN [EXPECTED]. Prints the compiler in use.
set -euo pipefail
found=$(rustc --version)
echo "Rust from '$1': $found"
if [[ -n ${2:-} && $found != *"$2"* ]]; then
    echo "warning: this repository was last checked with $2" >&2
fi
