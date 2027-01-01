#!/usr/bin/env bash
# Usage: stock.sh build|golden|golden-check
# The programs `build-stock` and `golden` are in the amigo-stock crate.
set -euo pipefail
golden=testdata/golden

has_program() {
    local metadata
    metadata=$(cargo metadata --locked --no-deps --format-version 1 --manifest-path crates/amigo-stock/Cargo.toml) || exit 1
    grep -qE "\"kind\":\[\"bin\"\][^}]*\"name\":\"$1\"" <<<"$metadata"
}

has_golden_files() {
    [[ -n $(find "$golden" -type f 2>/dev/null) ]]
}

# True if there is a program to run. Files without the program that made them are a fault.
golden_ready() {
    has_program golden && return
    if has_golden_files; then
        echo "error: $golden has files, but amigo-stock has no program golden to make them" >&2
        exit 1
    fi
    tools/nothing-to-run.sh 'golden packets' 'amigo-stock has no program golden'
    return 1
}

case $1 in
build)
    if has_program build-stock; then
        cargo run --locked -p amigo-stock --bin build-stock
    elif [[ -e crates/amigo-stock/stock.toml ]]; then
        echo "error: amigo-stock has stock.toml, but no program build-stock" >&2
        exit 1
    else
        tools/nothing-to-run.sh 'stock programs' 'amigo-stock has no program build-stock'
    fi
    ;;
golden)
    if golden_ready; then
        cargo run --locked -p amigo-stock --bin golden
    fi
    ;;
golden-check)
    golden_ready || exit 0
    # The files are made again in place, compared, and put back as they were.
    saved=target/golden-saved
    rm -rf "$saved" target/golden-new
    mkdir -p "$saved" "$golden"
    cp -Rp "$golden/." "$saved/"
    restore() {
        rm -rf target/golden-new
        mv "$golden" target/golden-new
        mkdir -p "$golden"
        cp -Rp "$saved/." "$golden/"
    }
    trap restore EXIT
    rm -rf "${golden:?}"/*
    cargo run --locked -p amigo-stock --bin golden
    if ! diff -r "$saved" "$golden"; then
        echo "error: the stock programs give other golden files than the ones in $golden" >&2
        echo "the new ones are in target/golden-new" >&2
        exit 1
    fi
    ;;
*)
    echo "usage: stock.sh build|golden|golden-check" >&2
    exit 2
    ;;
esac
