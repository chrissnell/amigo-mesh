#!/usr/bin/env bash
# Usage: check-locks.sh LOCKFILE... The workspaces have separate lock files. Fails if
# they hold different versions of a crate, because then the tests on a computer would
# not test what runs on the chip.
set -euo pipefail
for lock in "$@"; do
    [[ -f $lock ]] || { echo "error: $lock is missing" >&2; exit 1; }
    git check-ignore -q "$lock" && { echo "error: $lock is ignored by git" >&2; exit 1; }
done

awk '
    # Versions with the same key are compatible, so Cargo keeps one of them per file.
    function key(name, version, part) {
        split(version, part, /[.+-]/)
        if (part[1] != "0") return name " " part[1]
        if (part[2] != "0") return name " 0." part[2]
        return name " " version
    }
    function add() {
        if (name != "" && external) {
            k = key(name, version)
            if (!(k in first)) { first[k] = version; where[k] = file }
            else if (first[k] != version) {
                printf "error: %s is %s in %s but %s in %s\n", name, first[k], where[k], version, file
                bad = 1
            }
        }
        name = ""; version = ""; external = 0
    }
    FNR == 1 || /^\[\[package\]\]/ { add(); file = FILENAME }
    /^name = /    { split($0, q, "\""); name = q[2] }
    /^version = / { split($0, q, "\""); version = q[2] }
    /^source = /  { external = 1 }
    END { add(); if (bad) { print "use `cargo update CRATE --precise VERSION` to make them equal"; exit 1 } }
' "$@" >&2
echo "lock files: $# agree"
