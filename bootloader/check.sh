#!/usr/bin/env bash
# Checks the checked-in bootloader, without ESP-IDF. `build.sh check` proves where it came from.
set -euo pipefail
cd "$(dirname "$0")"
binary=esp32s3-rollback.bin
fail() { echo "error: $binary: $*" >&2; exit 1; }

shasum -a 256 --check --status "$binary.sha256" || fail 'is not the file whose hash is recorded'

# The ROM loads it from 0, and the partition table is at 0x8000.
size=$(wc -c <"$binary" | tr -d ' ')
[[ $size -le $((0x8000)) ]] || fail "ends at $size, after the start of the partition table"

# Bytes of the image header: magic, then flash mode, flash size and speed, chip, hash appended.
byte() { od -An -tu1 -j "$1" -N 1 "$binary" | tr -d ' '; }
[[ $(byte 0) == $((0xE9)) ]] || fail 'is not an image'
[[ $(byte 2) == 2 && $(byte 3) == $((0x40)) ]] || fail 'is not for flash with DIO, 40 MHz and 16 MB'
[[ $(byte 12) == 9 && $(byte 13) == 0 ]] || fail 'is not for the ESP32-S3'
[[ $(byte 23) == 1 ]] || fail 'has no hash'
stored=$(tail -c 32 "$binary" | od -An -v -tx1 | tr -d ' \n')
actual=$(head -c $((size - 32)) "$binary" | shasum -a 256 | cut -d' ' -f1)
[[ $stored == "$actual" ]] || fail 'does not match the hash it contains'

! LC_ALL=C grep -aE '/(Users|home|opt|build|source|output|root|tmp)/' "$binary" >/dev/null || fail 'contains a path'

printf 'bootloader: ok, ends at 0x%x of 0x8000\n' "$size"
