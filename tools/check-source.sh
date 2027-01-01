#!/usr/bin/env bash
# Usage: check-source.sh CRATE... Rules that no compiler checks.
set -euo pipefail
failed=0

# No code from GPL firmware. The brackets keep this file from matching itself.
status=0
git grep --untracked -iIn 'mesh[t]astic' -- ':!*.md' || status=$?
case $status in
0) echo "error: source files name a GPL project; its code must not be used here" >&2; failed=1 ;;
1) ;;
*) echo "error: git grep failed" >&2; exit 1 ;;
esac

for crate in "$@"; do
    for attribute in '#![no_std]' '#![forbid(unsafe_code)]'; do
        if ! grep -qxF "$attribute" "crates/$crate/src/lib.rs"; then
            echo "error: crates/$crate/src/lib.rs must contain $attribute" >&2
            failed=1
        fi
    done
done

[[ $failed -eq 0 ]] && echo "source rules: ok"
