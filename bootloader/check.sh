#!/usr/bin/env bash
# Usage: check.sh [MERGED_IMAGE...]
# Checks the checked-in bootloader, without ESP-IDF. `build.sh check` proves where it came from.
# A merged image must contain it unchanged, and an application with the same flash settings.
set -euo pipefail
directory=$(dirname "$0")
name=esp32s3-rollback.bin
binary=$directory/$name
fail() { echo "error: $name: $*" >&2; exit 1; }

(cd "$directory" && shasum -a 256 --check --status "$name.sha256") || fail 'is not the file whose hash is recorded'

# The ROM loads it from 0, and the partition table is at 0x8000.
size=$(wc -c <"$binary" | tr -d ' ')
[[ $size -le $((0x8000)) ]] || fail "ends at $size, after the start of the partition table"

# Bytes of the image header: magic, then flash mode, flash size and speed, chip, hash appended.
bytes() { od -An -tx1 -j "$2" -N "$3" "$1" | tr -d ' '; }
byte() { echo $((0x$(bytes "$binary" "$1" 1))); }
[[ $(byte 0) == $((0xE9)) ]] || fail 'is not an image'
[[ $(byte 2) == 2 && $(byte 3) == $((0x4F)) ]] || fail 'is not for flash with DIO, 80 MHz and 16 MB'
[[ $(byte 12) == 9 && $(byte 13) == 0 ]] || fail 'is not for the ESP32-S3'
[[ $(byte 23) == 1 ]] || fail 'has no hash'
stored=$(tail -c 32 "$binary" | od -An -v -tx1 | tr -d ' \n')
actual=$(head -c $((size - 32)) "$binary" | shasum -a 256 | cut -d' ' -f1)
[[ $stored == "$actual" ]] || fail 'does not match the hash it contains'

! LC_ALL=C grep -aE '/(Users|home|opt|build|source|output|root|tmp)/' "$binary" >/dev/null || fail 'contains a path'

printf 'bootloader: ok, ends at 0x%x of 0x8000\n' "$size"

# espflash writes its own options into the header of everything it saves or flashes.
application=$((0x10000))
for image in "$@"; do
    head -c "$size" "$image" | cmp -s - "$binary" || fail "is not the same in $image: espflash was given other flash settings"
    [[ $(bytes "$image" $application 1) == e9 ]] || fail "$image has no application at 0x10000"
    settings=$(bytes "$image" $((application + 2)) 2)
    [[ $settings == "$(bytes "$binary" 2 2)" ]] || fail "the application in $image has other flash settings: $settings"
    echo "bootloader: unchanged in $image, and the application has the same flash settings"
done
