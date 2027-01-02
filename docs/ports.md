# Ports

A port is a number from 0 to 65535 that says which application a message is for. Two applications
with the same port would read each other's messages as their own, so every published application
has a port in this list.

| Ports | Use |
|---|---|
| 0 to 15 | This library. Applications cannot use them. |
| 16 to 49151 (`0xBFFF`) | Registered, in the table below |
| 49152 to 65535 (`0xC000` to `0xFFFF`) | Private. Anyone can use them, for tests and for nodes that all belong to one person. They are never registered. |

## Registered ports

| Port | Application | Contents |
|---|---|---|
| 16 | [`rgb-sign`](../examples/rgb-sign) | Command: how the text of a sign looks. Answer: one byte. |
| 17 | [`sensor`](../examples/sensor) | Report: up to 12 readings of a distance. Answer: one byte. |

## To register a port

1. Take the lowest free number.
2. Open a pull request that adds a row to the table, with a link to the application and a
   description of its contents.

One port for each application is enough. Let the first byte of every message be the version of
its format. A receiver can then refuse what it does not know, and a new version needs no new port.

Ports are not secret, and do not protect anything. For commands, use `Filter::from_admin`, which
passes on only what somebody on the node's list has signed.
