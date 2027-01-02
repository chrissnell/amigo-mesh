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

### Stay away from 868.0 MHz

**Do not use exactly 868.0 MHz.** In Europe a limit for how much of the time a node may send changes there.
The signal lies on both sides of the edge, so the stricter limit counts, which is 0.1 % of the time. The
node soon has to be silent for most of each hour. If you change to it over the radio, the node may then be
unable to answer you, and it goes back to the old frequency: see
[Changing a node that is far away](#changing-a-node-that-is-far-away). Keep the whole signal away from the
edge: at least half the bandwidth, so for 62.5 kHz use 868.1 or 868.3 MHz instead.

## 5. Try it

- `advert` tells other nodes that yours is there. It does not say where, unless you `set lat` and `set lon`, and
  then `set advert.loc prefs`.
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

## Changing a node that is far away

With its password you can send the node the same commands over the radio. Some changes could cut you off. So
the node only **tries** these if they come over the radio:

| Change | The trial begins |
|---|---|
| `set radio` | With the next start, so type `reboot` after it |
| `set tx` with less power than before | At once |
| `region default` | At once |

**You have 15 minutes to keep the change.** Change your own device to the new settings if it needs them,
log in again, and then send any command, for example `ver`. The login alone is not enough. If you do nothing,
or if the node restarts meanwhile, it goes back to the old value. `trial` shows what is being tried.
At the node itself, over USB, `trial confirm` keeps the change and `trial revert` undoes it at once.

**For programs that sign their commands: wait for the reply to each command before you send the next.** The
first signed command and its reply show that both directions work, and only a second command after that
reply keeps the change. The node cannot see whether your program has received the reply. A program that
sends two commands without waiting can keep a change that has cut it off.

A change over USB needs no trial.

## If the node crashes

The node restarts by itself, and the settings, contacts and keys stay as they are. What happens next depends
on how often it has crashed in a row:

| Crashes in a row | The node |
|---|---|
| 1 or 2 | starts as always |
| 3 or more | starts in **safe mode**. It passes on messages and takes commands, over the radio and over USB, but the program on it that answers `ping` and the like does not run. |
| 5 or more | also leaves the contacts alone. They are not lost, but it does not know them in this time. |
| 7 or more | also uses the last settings that had worked for 10 minutes, and waits before each start, up to 10 minutes. During the wait it does not answer. |

Nothing is erased in safe mode. `reboot` ends it, and after 6 hours the node tries a normal start by itself.
If it crashes again, it goes back to safe mode at once. After 10 minutes without a crash in normal mode,
all earlier ones are forgotten. Turning the power off and on does not end safe mode.

With 7 crashes or more, a setting that you change is saved together with the other settings in use, which
are the older ones. So check the others too after that.

| Type | It shows |
|---|---|
| `crash` | The last crash in one line, or `-none-`. Send this line to whoever can repair it. It never holds a password, a key or the text of a message. |
| `crash clear` | Does not show that crash any more |
| `events` | The newest of the last 8 events, and how long ago they were: starts, safe mode, changes that were kept or undone, and a radio that failed |

All three also work over the radio.

**If the radio fails** and cannot be repaired, the node restarts up to three times. These restarts are no
crashes. After that it goes on without a radio, and tries it again every 10 minutes.

## Reading the log

The node writes a log to its USB port, between the answers to your commands. `set usb.log LEVEL` says how
much. Each level also shows everything from the levels above it:

| Level | What it shows |
|---|---|
| `warnings` | Only what is wrong. A new node has this level. |
| `info` | Also changes, restarts, and a summary every 5 minutes |
| `packets` | Also one line for each packet that it hears, passes on, drops or sends, and its state every minute |
| `details` | Also the path of each packet, and what can be read in it without a key |

**No level ever shows the text of a message, a password or a key that is secret.** But `details` does show
who sends packets to whom, as far as anybody with a radio can see it too. Think of that before you publish a
log.

### With the program `log-view`

`log-view` makes sentences of the log. In this repository:

```
cargo run -p log-view -- /dev/cu.usbmodem101
```

It only reads: it sends nothing to the node, and needs no internet. So set the level first, in your terminal
program, and then close that program, because only one can use the port. It can also read a saved log: give
the name of the file instead of the port. Packets look like this, with the time of day, or for a saved log
the time since the node started:

```
14:03:22  #24AF Text between two people, from E5 to B2 (Pier?), came through 2 repeaters: A1 (one of 2: Hill, Lake) > D4. We pass it on. [-100.00 dBm, SNR 5.00 dB]
14:03:22  #24AF We passed it on after 0.4 s: text between two people, from E5 to B2 (Pier?).
```

`#24AF` is the same for all lines about one packet. The other options:

| Option | What it does |
|---|---|
| `--explain` | Explains each type of packet, each route and each reason for a drop when it comes for the first time |
| `--map FILE` | Takes names from a saved copy of the public map. Save it with `curl -L -o map.json https://map.meshcore.io/api/v1/nodes` |
| `--near 12.5,-45.25` | Leaves out nodes that are more than 100 km from this place. `--within 30` makes it 30 km. |

**Names are often not certain.** A packet names its repeaters only by the first one, two or three bytes of
their keys. Many nodes have the same first byte. So `Pier?` means: of the nodes that are known here, only Pier
fits, but it can be another one that is not known. `one of 2` means that two known nodes fit. A name without
a question mark belongs to at least six bytes of a key. Names come from the map and from adverts with a good
signature, and anybody can choose any name.

### The lines themselves

Lines that begin with `@1` are for programs. After it are the time since the start in milliseconds, and then
fields as `name=value`. All lines about one packet have the same `hash`. New fields and events can be added
later, so a program must skip what it does not know.

| `event=` | Level | What it says |
|---|---|---|
| `start` | always | The version, and why the node has started |
| `heard`, `relayed`, `dropped`, `sent` | `packets` | What became of a packet: `heard` is handled here, `relayed` will be passed on, `dropped` has a `reason`, and `sent` has gone out. An advert or a login can have a second line once it is checked. |
| `damaged` | `packets` | A packet that could not be received whole |
| `status` | `packets` | Battery, noise, faults and free memory, every minute |
| `path` | `details` | `way` is `received` or `sent`. `payload` is the length in bytes. `path` has the prefixes of the repeaters one after the other, each with `path_size` bytes. In a flood they are those it came through, in this order. In a direct packet they are those it still has to go through. `region` has the codes of a region. They are calculated anew for each packet, so they do not tell its name. |
| `advert` | `details` | The first six bytes of the key, the type, the name, the position and the time that a node announces. Spaces in the name are shown as `_`. |
| `signature` | `details` | Whether the signature of that advert is good. Without this line, it was not checked. |
| `address` | `details` | The first byte of the keys of receiver and sender. A login has more of the sender's key. |
| `channel` | `details` | One byte that is calculated from the key of the channel. Several channels can have the same. |
| `trace` | `details` | The route of a trace, and the SNR at each repeater so far. `..` means that the rest did not fit. |
| `search`, `found` | `details` | A search for the nodes nearby, and an answer to one |
| `waited` | `details` | How long a packet waited here from the decision to pass it on until the radio began with it |
| `repeat` | `details` | A packet that this node sent before, heard again: see below |
| `summary`, `drops` | `info` | What was counted in the last 5 minutes, and why packets were dropped |
| `stacks` | `info` | Memory that was never used, after 5 minutes and then every hour |

If the node has more to say than the computer reads, it throws lines away and says how many:
`[3 log lines lost]`.

### Is this repeater useful?

When another repeater passes on a flood, this node often hears it again. The log then has `event=repeat`,
with `of=own` for a packet that this node made, and `of=relayed` for one that it passed on. For a flood that
it passed on, `through_us` says more:

- `yes`: the path begins with exactly the path that this node sent, with its own prefix at the end, and then
  goes on. So the next repeater had the packet from here.
- `no`: the packet took another way.
- `unknown`: the copy came before this node had sent the packet itself, or it is too long ago.

`came_back` in the summary counts the packets with at least one `yes`, and `relayed_floods` is the number of
floods that were passed on. Direct packets are in neither, because repeaters leave no mark in them.

What this count **can** tell you: if it goes up, other repeaters take packets from this one. What it
**cannot** tell you:

- **It is not proof.** With prefixes of one byte, one node in 256 has the same prefix as yours. If such a
  node stands at the same place in the same path, its packets are counted too. That is rare with one byte,
  and much rarer with two or three.
- **A low number does not mean that the repeater is useless.** It only counts what this node hears again. A
  person who got the message from you directly does not repeat it, and a repeater that hears you may be too
  weak for you to hear.
- **It does not say that you were needed.** The packet may also have arrived some other way.

## If something is wrong

| You see | Try |
|---|---|
| `Error, no frequency` | Step 4, and then `reboot` |
| `Error, invalid radio params` | The board can use 863 to 928 MHz, and the four numbers must fit together |
| Nothing arrives | Compare `get radio` with a node that works. All four numbers must be equal. |
| The node does not say why | `set usb.log info` shows more, and `set usb.log packets` every packet. See [Reading the log](#reading-the-log). |
| The log says `safe mode` | See [If the node crashes](#if-the-node-crashes), and type `crash` |
| You want to begin again | `erase confirm` deletes all settings, contacts and **the key of the node**. To others it is then a new node. |
