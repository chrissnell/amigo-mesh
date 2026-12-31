"""Usage: inspect-build.py CODE SYMBOLS MAP BINARY. Runs inside the ESP-IDF image.

Checks in the linked program what the settings promise, because a renamed setting would be
ignored without an error.
"""

import re
import struct
import sys

code, symbols, link_map = (open(path).read() for path in sys.argv[1:4])
binary = open(sys.argv[4], "rb").read()


def fail(text):
    sys.exit(f"error: {text}")


def function(name):
    match = re.search(rf"^[0-9a-f]+ <{name}>:\n(.*?)(?=^[0-9a-f]+ <|\Z)", code, re.M | re.S)
    return match[1] if match else fail(f"{name} is not linked")


# Without rollback this function only reads.
if "<write_otadata" not in function("bootloader_utility_get_selected_boot_partition"):
    fail("the bootloader does not change the state of an image on trial")
if "<wdt_hal_enable" not in function("bootloader_config_wdt"):
    fail("the bootloader does not start its watchdog")
print("check: the program has the code for rollback and for the watchdog")

# The ROM's functions are always in the symbol table, as fixed addresses ("A"). They would be used
# only if one of those addresses were in the program. The other way to write an eFuse is its
# controller, which needs the word 0x5A5A.
writes = re.compile(r"efuse.*(burn|program|write)|(burn|program|write).*efuse", re.I)
addresses = {"the opcode for eFuse writes": 0x5A5A}
for line in symbols.splitlines():
    address, kind, name = line.split()[-3:] if len(line.split()) == 3 else ("0", "U", "")
    if writes.search(name):
        if kind != "A":
            fail(f"{name} is linked, and writes eFuses")
        addresses[name] = int(address, 16)
if len(addresses) < 2:
    fail("the ROM's functions that write eFuses were not found, so nothing was checked")
for name, address in addresses.items():
    if struct.pack("<I", address) in binary:
        fail(f"{name} is used")
print("check: nothing in the program can write eFuses")

# LICENSES.txt is written for these. Another library may need another notice.
known = "bootloader_support efuse esp_bootloader_format esp_hal_security esp_hw_support esp_rom hal log main".split()
section = r"^ (?:\.\S+)?\s+0x([0-9a-f]+)\s+0x([0-9a-f]+)\s+\S*?lib([\w+-]+)\.a\("
memory = link_map.split("Linker script and memory map")[1]
used = {
    library
    for address, size, library in re.findall(section, memory, re.M)
    if int(size, 16) and 0x3FC00000 <= int(address, 16) < 0x40400000
}
if not used or used - set(known):
    fail(f"unexpected libraries: {sorted(used - set(known))}")
print("check: linked from ESP-IDF's own components only:", *sorted(used))
