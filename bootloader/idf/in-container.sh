#!/usr/bin/env bash
# Usage: in-container.sh DIRECTORY VERSION. Runs inside the ESP-IDF image; see ../build.sh.
set -euo pipefail
directory=$1
expected=$2
export IDF_CCACHE_ENABLE=0 IDF_COMPONENT_MANAGER=0

fail() { echo "error: $*" >&2; exit 1; }
found=$(git -C "$IDF_PATH" describe --tags --dirty)
[[ $found == "$expected" ]] || fail "the image has ESP-IDF $found, not $expected"

mkdir -p "$(dirname "$directory")"
cp -r /source "$directory"
cd "$directory"
idf.py -B out bootloader

# ---- The settings that this build used ----

config=out/bootloader/config/sdkconfig.h
is() { grep -qxF "#define CONFIG_$1 $2" "$config" || fail "CONFIG_$1 is not $2"; }
off() { ! grep -qE "^#define CONFIG_$1 " "$config" || fail "CONFIG_$1 is on"; }
is IDF_TARGET_ESP32S3 1
is BOOTLOADER_APP_ROLLBACK_ENABLE 1
is BOOTLOADER_WDT_ENABLE 1
is BOOTLOADER_WDT_TIME_MS 9000
is PARTITION_TABLE_OFFSET 0x8000
is ESPTOOLPY_FLASHMODE_DIO 1
is ESPTOOLPY_FLASHFREQ_80M 1
is ESPTOOLPY_FLASHSIZE_16MB 1
off BOOTLOADER_APP_ANTI_ROLLBACK
off SECURE_BOOT
off SECURE_FLASH_ENC_ENABLED
off SECURE_SIGNED_ON_BOOT
off SECURE_SIGNED_APPS
off BOOTLOADER_SKIP_VALIDATE_IN_DEEP_SLEEP
off BOOTLOADER_SKIP_VALIDATE_ON_POWER_ON
off BOOTLOADER_SKIP_VALIDATE_ALWAYS
off BOOTLOADER_FACTORY_RESET
off BOOTLOADER_APP_TEST
off EFUSE_VIRTUAL
echo "check: ESP-IDF $found: rollback on, watchdog 9000 ms, flash at 80 MHz, secure boot, flash encryption and eFuse rollback off"

# ---- What the compiler made of them ----

elf=out/bootloader/bootloader.elf
xtensa-esp32s3-elf-objdump -d "$elf" >code.txt
xtensa-esp32s3-elf-nm "$elf" >symbols.txt
python3 inspect-build.py code.txt symbols.txt out/bootloader/bootloader.map out/bootloader/bootloader.bin

cp out/bootloader/bootloader.bin /output/
