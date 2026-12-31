#!/usr/bin/env bash
# Usage: outdated.sh HOST_RUST ESP_RUST WORKSPACE...
# Looks for newer toolchains and stock releases, and for security advisories.
set -uo pipefail
host=$1 esp=$2
shift 2
failed=0

echo '== Toolchains'
echo "host: checked with $host"
rustup check # exits with 100 if there is an update
latest=$(curl -fsSL https://api.github.com/repos/esp-rs/rust-build/releases/latest |
    sed -n 's/^ *"tag_name": *"v\{0,1\}\([^"]*\)".*/\1/p')
[[ -n $latest ]] || { echo 'error: could not read the newest Xtensa release' >&2; failed=1; }
echo "Xtensa: checked with $esp, newest ${latest:-unknown}"

echo; echo '== Stock MeshCore, newest versions'
tags=$(git ls-remote --tags --refs https://github.com/meshcore-dev/MeshCore) || failed=1
grep -oE 'v[0-9]+(\.[0-9]+)+$' <<<"$tags" | sort -urV | sed -n 1,3p

echo; echo '== Security advisories'
for workspace in "$@"; do
    echo "advisories: $workspace"
    cargo deny --config "$PWD/deny.toml" --manifest-path "$workspace/Cargo.toml" check advisories || failed=1
done
exit "$failed"
