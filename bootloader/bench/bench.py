#!/usr/bin/env python3
"""Tests on a board that the bootloader undoes a bad update. See README.md beside this file.

Usage: bench.py list
       bench.py images
       bench.py run TEST --port PORT

Run it from the root of the repository. The Makefile sets ESPFLASH, BOOTLOADER and PARTITIONS.
"""

import argparse
import os
import random
import re
import struct
import subprocess
import sys
import time
import zlib
from pathlib import Path

ESPFLASH = os.environ.get("ESPFLASH", "espflash")
BOOTLOADER = os.environ.get("BOOTLOADER", "bootloader/esp32s3-rollback.bin")
PARTITIONS = os.environ.get("PARTITIONS", "amigo-mesh/partitions/16mb.csv")
CHIP = ["--chip", "esp32s3"]
ELF_DIR = Path("bootloader/bench/target/xtensa-esp32s3-none-elf/release")
WORK = Path("bootloader/bench/target/run")

SECTOR = 0x1000
IMAGES = ["stable", "good", "panics", "hangs", "silent", "waits"]
STATES = {0: "New", 1: "PendingVerify", 2: "Valid", 3: "Invalid", 4: "Aborted", 0xFFFFFFFF: "Undefined"}
# Where identity and settings are kept. No image may touch them.
KEPT = ["lkg", "core_a", "core_b"]


class Failed(Exception):
    pass


def partitions():
    table = {}
    for line in Path(PARTITIONS).read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            name, _, _, offset, size = [field.strip() for field in line.split(",")]
            table[name] = (int(offset, 0), int(size, 0))
    return table


# ---- otadata ----


def entry(sequence, state):
    """One entry of `otadata`, as `esp_ota_select_entry_t` in ESP-IDF, and the rest of its sector."""
    number = struct.pack("<I", sequence)
    checksum = zlib.crc32(number, 0xFFFFFFFF)
    data = number + b"\xff" * 20 + struct.pack("<II", state, checksum)
    return data.ljust(SECTOR, b"\xff")


def read_entries(data):
    """`None` for an entry that is empty or damaged."""
    entries = []
    for offset in (0, SECTOR):
        sequence, state, checksum = struct.unpack("<I20xII", data[offset : offset + 32])
        good = sequence != 0xFFFFFFFF and checksum == zlib.crc32(data[offset : offset + 4], 0xFFFFFFFF)
        entries.append((sequence, STATES.get(state, hex(state))) if good else None)
    return entries


# ---- Images ----


def save_image(name):
    path = WORK / f"{name}.bin"
    command = [ESPFLASH, "save-image", *CHIP, "--flash-size", "16mb", "--partition-table", PARTITIONS]
    subprocess.run([*command, str(ELF_DIR / name), str(path)], check=True, stdout=subprocess.DEVNULL)
    return path


def damaged_image():
    """`good` with one bit changed in the middle. Header and size stay correct, the hash does not."""
    data = bytearray(save_image("good").read_bytes())
    if data[0] != 0xE9 or data[23] != 1:
        raise Failed("the image has no hash, so damage would not be found")
    data[len(data) // 2] ^= 0x10
    path = WORK / "damaged.bin"
    path.write_bytes(data)
    return path


def image(name):
    return damaged_image() if name == "damaged" else save_image(name)


# ---- The board ----


class Board:
    def __init__(self, port):
        self.connect = [*CHIP, "--port", port, "--non-interactive"]

    def espflash(self, command, *arguments):
        print("  $", ESPFLASH, command, *arguments, flush=True)
        subprocess.run([ESPFLASH, command, *self.connect, *arguments], check=True)

    def install(self, elf):
        """The same options as `make flash`, and it also clears the journal."""
        self.espflash(
            "flash",
            *("--flash-size", "16mb", "--bootloader", BOOTLOADER, "--partition-table", PARTITIONS),
            *("--target-app-partition", "ota_0", "--erase-parts", "otadata,kv", str(elf)),
        )

    def write(self, offset, path):
        self.espflash("write-bin", hex(offset), str(path))

    def read(self, offset, size, path):
        self.espflash("read-flash", hex(offset), hex(size), str(path))
        return path.read_bytes()

    def reset(self):
        self.espflash("reset")

    def wait(self, seconds):
        time.sleep(seconds)

    def cut_power(self):
        input("  Remove ALL power now: the USB cable and the battery. Wait 5 s, connect again, then press Enter. ")


# ---- Tests ----


class Test:
    def __init__(self, update, seconds, first, final, resets=(), images=None, extra=0):
        self.update = update  # written to the second slot
        self.seconds = seconds  # until it has ended one way or the other
        self.first = first  # the update's lines in the journal, in order
        self.final = final  # state of the update in `otadata` at the end
        self.resets = resets  # reasons for the reset that ended the update
        self.extra = extra  # further restarts at the end


WATCHDOG = ("CoreRtcWdt", "SysRtcWdt")
TESTS = {
    "good_image_is_kept": Test("good", 8, ["start", "marked-valid"], "Valid", extra=2),
    "panicking_image_reverts": Test("panics", 10, ["start", "panicking"], "Aborted", ("CoreSw",)),
    "hang_before_main_reverts": Test("hangs", 25, [], "Aborted", ("SysRtcWdt",)),
    "silent_image_reverts": Test("silent", 20, ["start", "silent"], "Aborted", WATCHDOG),
    "power_cut_while_pending_reverts": Test("waits", 8, ["start", "waiting"], "Aborted", ("ChipPowerOn",)),
    "damaged_image_never_starts": Test("damaged", 10, [], "Aborted", extra=1),
    "after_rollback_old_image_does_not_mark_bad_slot": Test(
        "panics", 10, ["start", "panicking"], "Aborted", ("CoreSw",), extra=3
    ),
}


FIELDS = {"image", "event", "booted", "selected", "state", "reset"}


def journal(data):
    lines = data.split(b"\xff", 1)[0].decode("ascii", "replace").splitlines()
    entries = [dict(re.findall(r"(\w+)=(\S+)", line)) for line in lines]
    if any(set(entry) != FIELDS for entry in entries):
        raise Failed("the journal cannot be read")
    return entries


def expect(condition, text):
    print(f"  {'ok  ' if condition else 'FAIL'} {text}")
    if not condition:
        raise Failed(text)


def check(test, before, entries, lines, kept):
    """`before` is the number of journal lines from before the update was started."""
    for line in lines:
        print("  |", *(f"{key}={value}" for key, value in line.items()))
    old, new = lines[:before], lines[before:]
    update = test.update
    good = test.final == "Valid"

    expect(old and all(line["image"] == "stable" for line in old), "the old image ran before the update")
    expect(all(line["booted"] == "Ota0" for line in old), "it ran from the first slot")

    starts = [line for line in new if line["event"] == "start"]
    of_update = [line for line in new if line["image"] != "stable"]
    after = [line for line in new if line["image"] == "stable"]
    expect([line["event"] for line in of_update[: len(test.first)]] == test.first, f"the update wrote {test.first}")
    if test.first:
        expect(of_update[0]["image"] == update, f"the update is `{update}`")
        expect(of_update[0]["booted"] == "Ota1", "it ran from the second slot")
        expect(of_update[0]["state"] == "PendingVerify", "the bootloader had put it on trial")
    else:
        expect(not of_update, "the update never got as far as writing a line")

    if good:
        expect(not after, "the old image never started again")
        expect(len(starts) >= 1 + test.extra, f"the update started {len(starts)} times")
        later = [line["event"] for line in of_update[2:]]
        expect(set(later) <= {"start", "nothing-to-confirm"}, "it marked itself valid only once")
        expect(all(line["state"] == "Valid" for line in of_update[1:]), "it stayed valid")
    else:
        expect(len(of_update) == len(test.first), "the update started at most once")
        expect(len(after) >= 2 * (1 + test.extra), "the old image started again, each time")
        expect(new[len(of_update) :] == after, "and nothing else ran after that")
        expect(all(line["booted"] == "Ota0" for line in after), "it ran from the first slot")
        expect(all(line["selected"] == "Ota1" for line in after), "`otadata` still selects the second slot")
        if test.resets:
            expect(after[0]["reset"] in test.resets, f"the update was ended by {' or '.join(test.resets)}")
        answers = [line["event"] for line in after if line["event"] != "start"]
        expect(set(answers) == {"other-slot-selected"}, "the old image did not mark the bad slot valid")
        states = [line["state"] for line in after]
        if update == "damaged":
            # The bootloader changes the state before it checks the image.
            expect(states[0] == "PendingVerify", "the old image saw a trial that was not its own")
            states = [state for state in states if state != "PendingVerify"]
        expect(states and set(states) == {"Aborted"}, "the update is marked as aborted")

    expect(entries[0] == (1, "Valid"), "the entry of the old image is valid")
    expect(entries[1] == (2, test.final), f"the entry of the update is {test.final}")
    for name, unchanged in kept.items():
        expect(unchanged, f"{name} is unchanged")


def run(name, board):
    test = TESTS[name]
    table = partitions()
    WORK.mkdir(parents=True, exist_ok=True)
    update = image(test.update)
    selection = WORK / "select.bin"
    selection.write_bytes(entry(2, 0))
    patterns = {}
    for part in KEPT:
        patterns[part] = WORK / f"{part}.bin"
        patterns[part].write_bytes(random.Random(part).randbytes(table[part][1]))

    print(f"{name}: installing the old image")
    board.install(ELF_DIR / "stable")
    for part, path in patterns.items():
        board.write(table[part][0], path)
    board.wait(3)

    print(f"{name}: writing `{test.update}` to the second slot")
    board.write(table["ota_1"][0], update)
    board.wait(3)
    before = len(journal(board.read(*table["kv"], WORK / "journal.bin")))
    # The second entry of `otadata`. The reset at the end of this command starts the update.
    board.write(table["otadata"][0] + SECTOR, selection)
    # The old image may have run once more between those two commands.
    print(f"{name}: waiting {test.seconds} s")
    board.wait(test.seconds)
    if "ChipPowerOn" in test.resets:
        board.cut_power()
        board.wait(3)
    for _ in range(test.extra):
        board.reset()
        board.wait(3)

    print(f"{name}: reading the result")
    entries = read_entries(board.read(*table["otadata"], WORK / "otadata.bin"))
    lines = journal(board.read(*table["kv"], WORK / "journal.bin"))
    kept = {
        part: board.read(*table[part], WORK / f"{part}-after.bin") == path.read_bytes()
        for part, path in patterns.items()
    }
    while before < len(lines) and lines[before]["image"] == "stable" and lines[before]["state"] == "Valid":
        before += 1
    check(test, before, entries, lines, kept)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("list")
    commands.add_parser("images")
    run_parser = commands.add_parser("run")
    run_parser.add_argument("test", choices=TESTS)
    run_parser.add_argument("--port", required=True)
    arguments = parser.parse_args()

    if arguments.command == "list":
        print("\n".join(TESTS))
        return
    WORK.mkdir(parents=True, exist_ok=True)
    if arguments.command == "images":
        slot = partitions()["ota_1"][1]
        for name in [*IMAGES, "damaged"]:
            size = image(name).stat().st_size
            print(f"{name:10} {size:8} bytes")
            if size > slot:
                sys.exit(f"error: {name} is larger than the second slot")
        return
    try:
        run(arguments.test, Board(arguments.port))
    except Failed as failure:
        sys.exit(f"{arguments.test}: FAIL: {failure}")
    except subprocess.CalledProcessError as failure:
        sys.exit(f"{arguments.test}: NOT FINISHED: espflash ended with {failure.returncode}")
    print(f"{arguments.test}: PASS")


if __name__ == "__main__":
    main()
