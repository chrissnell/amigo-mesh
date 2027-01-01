#!/usr/bin/env bash
# Usage: apps.sh clippy|build|size|image|dist|flash DIRECTORY...
# `flash` also reads BOARD and PORT. The Makefile sets ESPFLASH, BOOTLOADER and PARTITIONS.
# An application that has the features `v4` and `v4-r8` is built once for each.
set -euo pipefail
root=$PWD
action=$1
shift
target=xtensa-esp32s3-none-elf
# The same as in the bootloader. `apps.sh image` checks that.
chip=(--chip esp32s3 --flash-size 16mb --flash-mode dio --flash-freq 80mhz)

boards() {
    local board found=0
    for board in v4 v4-r8; do
        if grep -qE "^$board *=" "$1/Cargo.toml"; then
            echo "$board"
            found=1
        fi
    done
    [[ $found -eq 1 ]] || echo default
}

# Each board has a directory of its own, so that one build does not replace another.
# Cargo runs in the application's directory, because its .cargo/config.toml is there.
in_app() {
    local app=$1 board=$2 command=$3
    shift 3
    local features=()
    [[ $board == default ]] || features=(--features "$board")
    (cd "$app" && cargo "$command" --locked --release --target-dir "target/$board" ${features[@]+"${features[@]}"} "$@")
}

elf() {
    echo "$1/target/$2/$target/release/$(basename "$1")"
}

# Never leave these to espflash: its own bootloader cannot undo a bad update, and its own
# partition table has no place for our data.
if [[ $action == flash || $action == dist || $action == image ]]; then
    for file in "$BOOTLOADER" "$PARTITIONS"; do
        [[ -f $file ]] || { echo "error: $file is missing" >&2; exit 1; }
    done
    bootloader/check.sh
fi

if [[ $# -eq 0 ]]; then
    tools/nothing-to-run.sh "$action of firmware" 'no applications'
    exit
fi

[[ $action != dist ]] || { rm -rf target/dist && mkdir -p target/dist; }
[[ $action != size ]] || printf '%-28s %10s %10s %10s %10s\n' 'firmware (bytes)' flash 'code RAM' 'data RAM' 'stack left'

for app in "$@"; do
    for board in $(boards "$app"); do
        name=$(basename "$app")-$board
        case $action in
        clippy)
            echo "clippy: $app, board $board"
            in_app "$app" "$board" clippy -- -D warnings
            ;;
        build)
            echo "build: $app, board $board"
            in_app "$app" "$board" build
            ;;
        size)
            # By address: flash is mapped at 0x3C and 0x42, code RAM at 0x40, data RAM at
            # 0x3F. The `_dummy` sections only reserve addresses.
            xtensa-esp32s3-elf-size -A "$(elf "$app" "$board")" | awk -v name="$name" '
                $1 ~ /_dummy$/ || $3 !~ /^[0-9]+$/ { next }
                $1 == ".stack" { stack = $2; next }
                { top = int($3 / 16777216) }
                top == 60 || top == 66 { flash += $2 }
                top == 64 { code += $2; flash += $2 }
                top == 63 { data += $2; if ($1 ~ /^\.data/) flash += $2 }
                END { printf "%-28s %10d %10d %10d %10d\n", name, flash, code, data, stack }'
            ;;
        image)
            mkdir -p target/images
            "$ESPFLASH" save-image "${chip[@]}" --merge --skip-padding --bootloader "$BOOTLOADER" \
                --partition-table "$PARTITIONS" --target-app-partition ota_0 \
                "$(elf "$app" "$board")" "target/images/$name.bin" >/dev/null
            bootloader/check.sh "target/images/$name.bin"
            ;;
        dist)
            cp "$(elf "$app" "$board")" "target/dist/$name.elf"
            "$ESPFLASH" save-image "${chip[@]}" --partition-table "$PARTITIONS" \
                "$(elf "$app" "$board")" "target/dist/$name.bin"
            ;;
        flash)
            [[ $board == default || $board == "${BOARD:-}" ]] || continue
            flashed=1
            in_app "$app" "$board" build
            # `otadata` may select the other slot. Without it the bootloader starts `ota_0`.
            "$ESPFLASH" flash "${chip[@]}" --port "$PORT" --non-interactive --monitor \
                --bootloader "$BOOTLOADER" --partition-table "$PARTITIONS" \
                --target-app-partition ota_0 --erase-parts otadata \
                "$(elf "$app" "$board")"
            ;;
        *)
            echo "apps.sh: unknown action $action" >&2
            exit 2
            ;;
        esac
    done
done

case $action in
flash)
    [[ -n ${flashed:-} ]] || { echo "flash: choose the board: BOARD=$(boards "$1" | paste -sd'|' -)" >&2; exit 1; }
    ;;
dist)
    cp "$BOOTLOADER" target/dist/bootloader-esp32s3.bin
    cp bootloader/LICENSES.txt target/dist/bootloader-LICENSES.txt
    cp "$PARTITIONS" target/dist/partitions-16mb.csv
    cd target/dist
    shasum -a 256 -- * >"$root/target/SHA256SUMS"
    mv "$root/target/SHA256SUMS" .
    cat SHA256SUMS
    ;;
esac
