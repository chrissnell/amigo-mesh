# Bootloader

`esp32s3-rollback.bin` is the second-stage bootloader of ESP-IDF, built from unmodified source.
Only its settings differ from the one that `espflash` brings along: a new image that restarts
before it has been marked valid is never started again, and the previous image comes back.

| | |
|---|---|
| ESP-IDF | v6.1.1 |
| Built in | `espressif/idf`, by the digest in `version.env` |
| SHA-256 | in `esp32s3-rollback.bin.sha256` |
| Settings | `idf/sdkconfig.defaults` |
| Flash | DIO, 80 MHz, 16 MB |
| Licence | Apache-2.0 and MIT, in `LICENSES.txt`. Pass that file on together with the binary. |

Secure boot, flash encryption and rollback protection by eFuse are off, because they cannot be
undone. The build fails if the program contains anything that writes an eFuse.

## Installing it

`make flash` always installs it, together with our partition table, and clears `otadata`, so that
the board starts the image just written. By hand, with the files of a release:

```
espflash flash --chip esp32s3 --flash-size 16mb --flash-mode dio --flash-freq 80mhz \
    --bootloader bootloader-esp32s3.bin --partition-table partitions-16mb.csv --target-app-partition ota_0 --erase-parts otadata \
    heltec-v4-v4-r8.elf
```

Do not leave out the flash options. `espflash` writes them into the header of the bootloader, and
takes 40 MHz if it is not told otherwise. `make verify` fails if the bootloader and an application
have different ones.

## Building it again

Needs Docker, and 13 GB of space in it.

| Command | |
|---|---|
| `make bootloader-check` | Builds it twice from source, and compares both with the checked-in file |
| `bootloader/build.sh build` | Replaces the checked-in file and its hash, after a change of settings or version |

`make verify` needs no Docker. It checks the hash, the size (it must end below 0x8000, where the
partition table starts) and the image header.

## Testing it

On a board, with the images in `bench/`. See `bench/README.md`.
