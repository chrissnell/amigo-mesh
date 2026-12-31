#!/usr/bin/env bash
# Builds the bootloader in a container with ESP-IDF, as named in version.env.
#
#   build.sh build   builds it and replaces the checked-in binary and its hash
#   build.sh check   builds it twice, and compares both with the checked-in binary
#
# The image needs 13 GB of disk. DOCKER names another command than `docker`.
set -euo pipefail
cd "$(dirname "$0")"
# shellcheck source=bootloader/version.env disable=SC1091
source ./version.env
docker=${DOCKER:-docker}
binary=esp32s3-rollback.bin
output=$(mktemp -d "$PWD/build.XXXXXX")
trap 'rm -rf "$output"' EXIT

# In different directories, so that a stored path would show as a difference. Without network:
# everything must come from the image.
build() {
    mkdir "$output/$1"
    "$docker" run --rm --network none \
        --volume "$PWD/idf:/source:ro" --volume "$output/$1:/output" \
        "$IDF_IMAGE" bash /source/in-container.sh "/build/$1" "$IDF_VERSION" >"$output/$1.log" 2>&1 ||
        { tail -40 "$output/$1.log" >&2; exit 1; }
    sed -n 's/^check: //p' "$output/$1.log"
}

hash_of() {
    shasum -a 256 "$1" | cut -d' ' -f1
}

case ${1:-} in
build)
    build first
    cp "$output/first/bootloader.bin" "$binary"
    shasum -a 256 "$binary" >"$binary.sha256"
    ./check.sh
    ;;
check)
    build first
    build second-with-a-longer-path
    a=$(hash_of "$output/first/bootloader.bin")
    b=$(hash_of "$output/second-with-a-longer-path/bootloader.bin")
    c=$(hash_of "$binary")
    printf 'first build   %s\nsecond build  %s\nchecked in    %s\n' "$a" "$b" "$c"
    [[ $a == "$b" ]] || { echo 'error: two builds differ' >&2; exit 1; }
    [[ $a == "$c" ]] || { echo 'error: the checked-in binary is not what the source gives' >&2; exit 1; }
    ./check.sh
    ;;
*)
    sed -n '2,7s/^# \{0,1\}//p' "$0"
    exit 2
    ;;
esac
