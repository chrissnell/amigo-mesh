# Setting up a Heltec V4

This firmware turns a Heltec WiFi LoRa 32 V4 into a MeshCore node. It can send and receive messages,
and it can also be a repeater. You set it up over USB, with a terminal program.

**A new node is silent.** It has no frequency, so its radio stays off until you set one. **Setting a
frequency is what makes it transmit.** You are responsible for following the law where you are: which
frequencies you may use, with how much power and for how much of the time. This page cannot tell you
that, and the firmware cannot check all of it for you.

## 1. Put the firmware on the board

**This replaces what is on the board.** Settings and keys of another firmware are not taken over, so
save them first if you still need them.

Connect an antenna made for your frequency, and then the USB cable. In this repository:

```
make flash APP=apps/heltec-v4 BOARD=v4 PORT=/dev/cu.usbmodem101
```

- `BOARD` is `v4` or `v4-r8`. Some pins differ, so do not guess. Look at what you bought.
- `PORT` is the board. On a Mac it is called `/dev/cu.usbmodem` and a number, and on Linux
  `/dev/ttyACM` and a number.

Afterwards the command shows what the node prints. Leave it with Ctrl-C.

## 2. Connect

Open the port with any terminal program, for example `screen /dev/cu.usbmodem101`. The speed does not
matter. Type `ver` and press Enter. The node answers with its version:

```
ver
  -> 0.1.0 (Build: 1 Jan 2027)
```

## 3. Name and password

Do this before you set the frequency, so that others see the right name from the start.

| Type | What it does |
|---|---|
| `set name Hilltop` | The name that others see, with up to 31 characters. Without one, it is the first 8 characters of the node's key. |
| `password` and a space and the password | Lets you log in to this node over the radio. **Without one, nobody can log in.** Use one that you use nowhere else, with up to 15 characters. |

The node repeats the password, so that you can see a mistake. Others can read it on your screen too.

## 4. Frequency

All nodes that should hear each other need the same four numbers: frequency in MHz, bandwidth in kHz,
spreading factor and coding rate. Ask the people who run the network near you, or copy them from a
MeshCore device that works there. Then type them without spaces in between, in this order:

```
set radio FREQUENCY,BANDWIDTH,SPREADING,CODING
```

The node answers `OK - reboot to apply`. Check with `get radio`. **From the next start on, the node
transmits.** When you are ready, type:

```
reboot
```

The board disconnects from USB for a moment, so you may have to open the port again. `get tx` shows the
power in dBm at the antenna, and `set tx 10` lowers it. The value is calculated for a typical board, not
measured on yours.

`tempradio` also takes a frequency. It transmits at once, without a restart, until its time is over.

If your network uses regions, add yours with `region def NAME`, and then type `region default NAME`.

## 5. Try it

- `advert` tells other nodes that yours is there.
- Send the text `ping` to the node from a contact. It answers `pong`. To `battery` it answers the voltage
  of its battery.

## As a repeater

`relay enable` makes the node pass on the messages of others, and `relay disable` ends it. A
repeater transmits much more often. It appears to others as a second node, with its own name and
password:

```
relay enable
use relay
set name Hilltop Repeater
password another-password
use endpoint
```

## If something is wrong

| You see | Try |
|---|---|
| `Error, no frequency` | Step 4, and then `reboot` |
| `Error, invalid radio params` | The board can use 863 to 928 MHz, and the four numbers must fit together |
| Nothing arrives | Compare `get radio` with a node that works. All four numbers must be equal. |
| The node does not say why | `set usb.log info` shows more, and `set usb.log packets` every packet |
| You want to begin again | `erase confirm` deletes all settings, contacts and **the key of the node**. To others it is then a new node. |
