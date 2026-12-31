# Tests of the bootloader on a board

Each test installs an old image, writes an update to the second slot, starts it, and then reads
from the board what happened.

**A test erases the board.** It replaces whatever firmware is on it, and overwrites identity and
settings with a test pattern. Use a board whose contents you do not need, or save them first:
`espflash read-flash --chip esp32s3 --port PORT 0 0x1000000 FILE`. That file contains the board's
private key.

| Area | What a test does to it |
|---|---|
| `0x0` to `0x9000` | Our bootloader and partition table |
| `otadata` | Erased, then the update is selected |
| `ota_0`, `ota_1` | The start of each: old image and update |
| `lkg`, `core_a`, `core_b` | Filled with a pattern, which must be the same at the end |
| `kv` | Erased. The images write their journal there. |
| All other partitions | Not touched |

Nothing is transmitted. Nothing needs to be connected except USB; a flash of 16 MB is expected.

## Running

```
make bootloader-test TEST=good_image_is_kept PORT=/dev/...
```

| `TEST` | The update | Besides the common conditions, it passes only if |
|---|---|---|
| `good_image_is_kept` | Marks itself valid | It still runs after three more restarts, and the old image never came back |
| `panicking_image_reverts` | Panics | The next start is the old image, after a software reset |
| `hang_before_main_reverts` | Hangs before `esp-hal` has started | The next start is the old image, after a reset by the RTC watchdog |
| `silent_image_reverts` | Starts a watchdog and never feeds it | The next start is the old image, after a watchdog reset |
| `power_cut_while_pending_reverts` | Waits, not yet valid | The next start is the old image, after power-on. **You remove all power, also the battery, when asked.** |
| `damaged_image_never_starts` | `good` with one bit changed | The update never writes a line, and the old image runs |
| `after_rollback_old_image_does_not_mark_bad_slot` | Panics | After four more restarts the old image still runs, and the update is still marked as aborted |

Common conditions: the bootloader had put the update on trial, it started only once, its state at
the end is `Valid` or `Aborted` as expected, the old image refused to mark the other slot valid,
and `lkg`, `core_a` and `core_b` are unchanged.

The last line is `TEST: PASS` or `TEST: FAIL: ` with the condition that was not met.
`NOT FINISHED` means that `espflash` failed. Then the test says nothing about the bootloader.

Do not open a serial monitor during a test. It can reset the board, and a reset ends a trial. Such
a reset shows in the journal as a reset reason that does not fit, and the test fails.

## Afterwards

The board has a test image and no valid identity. `make flash` installs real firmware, but leaves
the pattern in `lkg`, `core_a` and `core_b`. Erase it first:

```
espflash erase-flash --chip esp32s3 --port PORT
```
