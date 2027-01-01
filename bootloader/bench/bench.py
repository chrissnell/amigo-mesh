#!/usr/bin/env python3
"""Tests on a board that the bootloader undoes a bad update. See README.md beside this file.

Usage: bench.py list
       bench.py images
       bench.py run TEST --port PORT --mac MAC --logs DIRECTORY [--prefix NAME]

Run it from the root of the repository. The Makefile sets ESPFLASH, BOOTLOADER and PARTITIONS.
"""

import argparse
import fcntl
import os
import plistlib
import random
import re
import select
import struct
import subprocess
import sys
import termios
import threading
import time
import tty
import zlib
from pathlib import Path

ESPFLASH = os.environ.get("ESPFLASH", "espflash")
BOOTLOADER = os.environ.get("BOOTLOADER", "bootloader/esp32s3-rollback.bin")
PARTITIONS = os.environ.get("PARTITIONS", "crates/amigo-mesh/partitions/16mb.csv")
CHIP = ["--chip", "esp32s3"]
# The same as in the bootloader, or espflash changes its header.
FLASH = ["--flash-size", "16mb", "--flash-mode", "dio", "--flash-freq", "80mhz"]
ELF_DIR = Path("bootloader/bench/target/xtensa-esp32s3-none-elf/release")
WORK = Path("bootloader/bench/target/run")

SECTOR = 0x1000
IMAGES = ["stable", "good", "panics", "hangs", "silent", "waits"]
STATES = {0: "New", 1: "PendingVerify", 2: "Valid", 3: "Invalid", 4: "Aborted", 0xFFFFFFFF: "Undefined"}
# Where identity and settings are kept. No image may touch them.
KEPT = ["lkg", "core_a", "core_b"]


class Failed(Exception):
    pass


class WrongBoard(Exception):
    pass


class Log:
    """Everything goes to the terminal and to the file at once, so that a test can be followed."""

    def __init__(self):
        self.file = None
        self.lock = threading.Lock()
        self.at_line_start = True

    def open(self, path, first_line):
        self.file = open(path, "xb", buffering=0)
        self.say(first_line)
        print(f"log: {path}", flush=True)

    def raw(self, data):
        with self.lock:
            self._write(data)

    def say(self, text):
        with self.lock:
            self._write(b"" if self.at_line_start else b"\n")
            self._write(text.encode() + b"\n")

    def _write(self, data):
        if data:
            self.at_line_start = data.endswith(b"\n")
            sys.stdout.write(data.decode("utf-8", "replace"))
            sys.stdout.flush()
            if self.file:
                self.file.write(data)


log = Log()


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
    command = [ESPFLASH, "save-image", *CHIP, *FLASH, "--partition-table", PARTITIONS]
    subprocess.run([*command, str(ELF_DIR / name), str(path)], check=True, stdout=subprocess.DEVNULL)
    ours, theirs = Path(BOOTLOADER).read_bytes()[2:4], path.read_bytes()[2:4]
    if ours != theirs:
        raise Failed(f"{name} has other flash settings than the bootloader: {theirs.hex()}, not {ours.hex()}")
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


def usb_serial_number(port):
    """Of the USB device that has this port. Asks the computer, so no device notices."""
    if sys.platform == "darwin":
        tree = subprocess.run(["ioreg", "-a", "-r", "-c", "IOUSBHostDevice", "-l"], capture_output=True, check=True)
        return find_port(plistlib.loads(tree.stdout) if tree.stdout else [], None, port)
    # /sys/class/tty/NAME/device is the interface. Its parent is the USB device.
    path = Path("/sys/class/tty", Path(port).resolve().name, "device").resolve().parent / "serial"
    return path.read_text().strip() if path.is_file() else None


def find_port(nodes, serial, port):
    for node in nodes:
        number = node.get("USB Serial Number", serial)
        if port in (node.get("IOCalloutDevice"), node.get("IODialinDevice")):
            return number
        found = find_port(node.get("IORegistryEntryChildren", []), number, port)
        if found:
            return found
    return None


class Board:
    """Between two calls of `start` the chip stays in its loader, and no image runs."""

    def __init__(self, port, mac):
        self.port = port
        self.mac = mac.lower()
        self.identified = False
        self.reader = None

    def check_usb(self):
        """The ESP32-S3 gives its MAC address as the serial number. Checked before the port is
        opened, because opening it, or asking the chip, can already reset a board."""
        found = usb_serial_number(self.port)
        if (found or "").lower() != self.mac:
            raise WrongBoard(f"{self.port} is {found or 'not a USB device that was found'}, not {self.mac}")

    def espflash(self, command, *arguments):
        self.stop_reading()
        self.check_usb()
        if not self.identified:
            info = self.run("board-info")
            found = re.findall(rb"^MAC address:\s+(\S+)\s*$", info, re.M)
            if [mac.decode().lower() for mac in found] != [self.mac]:
                raise WrongBoard(f"the chip on {self.port} does not have the address {self.mac}")
            self.identified = True
        self.run(command, *arguments)

    def run(self, command, *arguments):
        line = [ESPFLASH, command, *CHIP, "--port", self.port, "--non-interactive", "--after", "no-reset", *arguments]
        log.say("  $ " + " ".join(line))
        output = b""
        with subprocess.Popen(line, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL) as process:
            while data := process.stdout.read1(4096):
                output += data
                log.raw(data)
        if process.returncode:
            raise subprocess.CalledProcessError(process.returncode, line)
        return output

    def install(self, elf):
        """The same options as `make flash`, and it also clears the journal."""
        self.espflash(
            "flash",
            *(*FLASH, "--bootloader", BOOTLOADER, "--partition-table", PARTITIONS),
            *("--target-app-partition", "ota_0", "--erase-parts", "otadata,kv", str(elf)),
        )

    def write(self, offset, path):
        self.espflash("write-bin", hex(offset), str(path))

    def read(self, offset, size, path):
        self.espflash("read-flash", hex(offset), hex(size), str(path))
        return path.read_bytes()

    def start(self):
        """Restarts the chip from flash, with the port already open so that no output is lost."""
        self.stop_reading()
        self.reader = Reader(self)
        self.reader.restart()
        self.reader.start()

    def stop_reading(self):
        if self.reader:
            self.reader.stop()
            self.reader = None

    def wait(self, seconds):
        time.sleep(seconds)
        if self.reader and self.reader.failure:
            raise self.reader.failure

    def cut_power(self):
        log.say("  Remove ALL power now: the USB cable and the battery. Wait 5 s, connect again, then press Enter.")
        input()
        # It may be another board now.
        self.identified = False


class Reader(threading.Thread):
    """Copies what the board prints to the log. Some resets make the port vanish for a moment."""

    def __init__(self, board):
        super().__init__(daemon=True)
        self.board = board
        self.stopping = threading.Event()
        self.failure = None
        self.file = None
        self.open()

    def open(self):
        self.board.check_usb()
        self.file = os.open(self.board.port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        tty.setraw(self.file)
        settings = termios.tcgetattr(self.file)
        # Closing the port must not move the control lines, because they can reset the chip.
        settings[2] = (settings[2] | termios.CLOCAL) & ~termios.HUPCL
        termios.tcsetattr(self.file, termios.TCSANOW, settings)

    def set_lines(self, dtr, rts):
        lines = struct.unpack("i", fcntl.ioctl(self.file, termios.TIOCMGET, struct.pack("i", 0)))[0]
        for line, on in ((termios.TIOCM_DTR, dtr), (termios.TIOCM_RTS, rts)):
            lines = lines | line if on else lines & ~line
        fcntl.ioctl(self.file, termios.TIOCMSET, struct.pack("i", lines))

    def restart(self):
        """What espflash does after flashing: RTS resets the chip, DTR off means start from flash."""
        self.set_lines(dtr=False, rts=False)
        time.sleep(0.1)
        self.set_lines(dtr=False, rts=True)
        time.sleep(0.1)
        self.set_lines(dtr=False, rts=False)

    def run(self):
        try:
            while not self.stopping.is_set():
                if self.file is None:
                    self.reopen()
                elif select.select([self.file], [], [], 0.1)[0]:
                    self.copy()
        except WrongBoard as failure:
            self.failure = failure

    def copy(self):
        try:
            data = os.read(self.file, 4096)
        except BlockingIOError:
            return
        except OSError:
            data = b""
        if data:
            log.raw(data)
        else:
            self.close()
            log.say("  (the port has gone)")

    def reopen(self):
        time.sleep(0.05)
        if not os.path.exists(self.board.port):
            return
        try:
            self.open()
        except (OSError, termios.error):
            self.close()
            return
        except WrongBoard:
            # The port can be there a moment before the computer's list of devices has it.
            time.sleep(0.5)
            self.open()
        log.say("  (the port is back)")

    def close(self):
        if self.file is not None:
            os.close(self.file)
            self.file = None

    def stop(self):
        self.stopping.set()
        self.join()
        self.close()


# ---- Tests ----


class Test:
    def __init__(self, about, update, seconds, first, final, resets=(), extra=0):
        self.about = about  # first line of the log
        self.update = update  # written to the second slot
        self.seconds = seconds  # until it has ended one way or the other
        self.first = first  # the update's lines in the journal, in order
        self.final = final  # state of the update in `otadata` at the end
        self.resets = resets  # reasons for the reset that ended the update
        self.extra = extra  # further restarts at the end


WATCHDOG = ("CoreRtcWdt", "SysRtcWdt")
TESTS = {
    "good_image_is_kept": Test(
        "An update that works marks itself valid, and must still run after more restarts.",
        "good", 8, ["start", "marked-valid"], "Valid", extra=3,
    ),
    "panicking_image_reverts": Test(
        "An update that panics must be undone: the old image must come back.",
        "panics", 10, ["start", "panicking"], "Aborted", ("CoreSw",),
    ),
    "hang_before_main_reverts": Test(
        "An update that hangs at its very start must be reset by the watchdog, and the old image must come back.",
        "hangs", 25, [], "Aborted", ("SysRtcWdt",),
    ),
    "silent_image_reverts": Test(
        "An update that starts and then stops answering must be reset by the watchdog, and the old image must come back.",
        "silent", 20, ["start", "silent"], "Aborted", WATCHDOG,
    ),
    "power_cut_while_pending_reverts": Test(
        "The power is cut while an update is on trial. The old image must come back.",
        "waits", 8, ["start", "waiting"], "Aborted", ("ChipPowerOn",),
    ),
    "damaged_image_never_starts": Test(
        "An update with one wrong bit must never start. The old image must run.",
        "damaged", 10, [], "Aborted", extra=1,
    ),
    "after_rollback_old_image_does_not_mark_bad_slot": Test(
        "After an update was undone, the old image must not mark it valid, however often the board restarts.",
        "panics", 10, ["start", "panicking"], "Aborted", ("CoreSw",), extra=4,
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
    log.say(f"  {'ok  ' if condition else 'FAIL'} {text}")
    if not condition:
        raise Failed(text)


def check(test, before, entries, lines, kept):
    """`before` is the number of journal lines from before the update was started."""
    for line in lines:
        log.say("  | " + " ".join(f"{key}={value}" for key, value in line.items()))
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

    log.say(f"{name}: installing the old image")
    board.install(ELF_DIR / "stable")
    for part, path in patterns.items():
        board.write(table[part][0], path)
    board.start()
    board.wait(4)

    log.say(f"{name}: writing `{test.update}` to the second slot")
    board.write(table["ota_1"][0], update)
    before = len(journal(board.read(*table["kv"], WORK / "journal.bin")))
    # The second entry of `otadata`.
    board.write(table["otadata"][0] + SECTOR, selection)
    log.say(f"{name}: starting the update, and waiting {test.seconds} s")
    board.start()
    board.wait(test.seconds)
    if "ChipPowerOn" in test.resets:
        board.cut_power()
        board.wait(4)
    for number in range(test.extra):
        log.say(f"{name}: restart {number + 1} of {test.extra}")
        board.start()
        board.wait(4)

    log.say(f"{name}: reading the result")
    entries = read_entries(board.read(*table["otadata"], WORK / "otadata.bin"))
    lines = journal(board.read(*table["kv"], WORK / "journal.bin"))
    kept = {
        part: board.read(*table[part], WORK / f"{part}-after.bin") == path.read_bytes()
        for part, path in patterns.items()
    }
    check(test, before, entries, lines, kept)


def run_logged(name, board, logs, prefix):
    """The first line of the log says what the test does, and the last one how it ended."""
    path = Path(logs) / f"{prefix}-{name}-{time.strftime('%H%M%S')}.log"
    log.open(path, f"{TESTS[name].about} It has passed if the last line here is `{name}: PASS`.")
    result = "NOT FINISHED: stopped"
    try:
        run(name, board)
        result = "PASS"
    except Failed as failure:
        result = f"FAIL: {failure}"
    except WrongBoard as failure:
        result = f"NOT FINISHED: wrong board: {failure}"
    except subprocess.CalledProcessError as failure:
        result = f"NOT FINISHED: {failure.cmd[0]} ended with {failure.returncode}"
    except (OSError, termios.error) as failure:
        result = f"NOT FINISHED: {failure}"
    finally:
        board.stop_reading()
        log.say(f"{name}: {result}")
    return result == "PASS"


def mac_address(text):
    if not re.fullmatch(r"([0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}", text):
        raise argparse.ArgumentTypeError("expected six bytes, as in 01:23:45:67:89:ab")
    return text


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("list")
    commands.add_parser("images")
    run_parser = commands.add_parser("run")
    run_parser.add_argument("test", choices=TESTS)
    run_parser.add_argument("--port", required=True)
    run_parser.add_argument("--mac", required=True, type=mac_address, help="the board that may be erased")
    run_parser.add_argument("--logs", required=True, help="directory for the log")
    run_parser.add_argument("--prefix", default="bootloader", help="start of the name of the log")
    arguments = parser.parse_args()

    if arguments.command == "list":
        print("\n".join(TESTS))
        return
    WORK.mkdir(parents=True, exist_ok=True)
    if arguments.command == "images":
        slot = partitions()["ota_1"][1]
        for name in [*IMAGES, "damaged"]:
            try:
                size = image(name).stat().st_size
            except Failed as failure:
                sys.exit(f"error: {failure}")
            print(f"{name:10} {size:8} bytes")
            if size > slot:
                sys.exit(f"error: {name} is larger than the second slot")
        return
    if not run_logged(arguments.test, Board(arguments.port, arguments.mac), arguments.logs, arguments.prefix):
        sys.exit(1)


if __name__ == "__main__":
    main()
