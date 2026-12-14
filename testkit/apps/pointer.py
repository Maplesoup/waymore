#!/usr/bin/env python3
"""A mouse on a wlroots compositor, for tests: headless compositors have
no pointer, and wtype only types. `pointer.py WIDTH HEIGHT` adds a virtual
pointer (zwlr_virtual_pointer_v1) on an output WIDTH x HEIGHT and keeps it
until stdin ends, doing a line of stdin at a time, each answered by `ok`
once the compositor has taken it:

- `move X Y`: to (X, Y) on the output;
- `nudge DX DY`: by (DX, DY), as a mouse moves (what a locked pointer's
  app hears);
- `wheel N`: N notches (positive: down, scrolling the content up);
- `press B`, `release B`: button B (evdev's: 272 left, 273 right).

Start it before the clients it points at: a pointer that came and went
with each action would be gone before they had bound it.

Only the standard library: the Wayland wire protocol, by hand."""

import os
import socket
import struct
import sys
import time


class Display:
    def __init__(self):
        path = os.path.join(os.environ["XDG_RUNTIME_DIR"], os.environ["WAYLAND_DISPLAY"])
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(path)
        self.next_id = 2
        self.buf = b""

    def new_id(self):
        self.next_id += 1
        return self.next_id - 1

    def send(self, obj, opcode, payload=b""):
        self.sock.sendall(struct.pack("<II", obj, (8 + len(payload)) << 16 | opcode) + payload)

    def message(self):
        """The next event: (object, opcode, payload)."""
        while True:
            if len(self.buf) >= 8:
                obj, word = struct.unpack_from("<II", self.buf)
                size = word >> 16
                if len(self.buf) >= size:
                    payload, self.buf = self.buf[8:size], self.buf[size:]
                    if obj == 1 and word & 0xFFFF == 0:
                        sys.exit(f"pointer.py: the compositor said: {string(payload, 8)[0]}")
                    return obj, word & 0xFFFF, payload
            data = self.sock.recv(65536)
            if not data:
                sys.exit("pointer.py: the compositor hung up")
            self.buf += data

    def roundtrip(self, on_event=lambda *_: None):
        """Every event until the compositor has taken all sent before."""
        callback = self.new_id()
        self.send(1, 0, struct.pack("<I", callback))  # wl_display.sync
        while True:
            obj, opcode, payload = self.message()
            if obj == callback:
                return
            on_event(obj, opcode, payload)


def string(payload, at):
    """The string at `at` in `payload`, and where what follows starts."""
    (n,) = struct.unpack_from("<I", payload, at)
    return payload[at + 4 : at + 4 + n - 1].decode(), at + 4 + (n + 3) // 4 * 4


def wire_string(s):
    b = s.encode() + b"\0"
    return struct.pack("<I", len(b)) + b + b"\0" * (-len(b) % 4)


def main():
    width, height = map(int, sys.argv[1:3])
    d = Display()
    registry = d.new_id()
    d.send(1, 1, struct.pack("<I", registry))  # wl_display.get_registry
    globals_ = {}

    def on_global(obj, opcode, payload):
        if obj == registry and opcode == 0:
            (name,) = struct.unpack_from("<I", payload)
            interface, at = string(payload, 4)
            globals_.setdefault(interface, name)

    d.roundtrip(on_global)
    manager = "zwlr_virtual_pointer_manager_v1"
    if manager not in globals_ or "wl_seat" not in globals_:
        sys.exit(f"pointer.py: no {manager} or wl_seat")
    bound = {}
    for interface in ("wl_seat", manager):
        bound[interface] = d.new_id()
        payload = struct.pack("<I", globals_[interface]) + wire_string(interface) + struct.pack("<II", 1, bound[interface])
        d.send(registry, 0, payload)  # wl_registry.bind
    pointer = d.new_id()
    d.send(bound[manager], 0, struct.pack("<II", bound["wl_seat"], pointer))  # create_virtual_pointer
    d.roundtrip()
    print("ready", flush=True)

    def ms():
        return int(time.monotonic() * 1000) & 0xFFFFFFFF

    for line in sys.stdin:
        action, *args = line.split()
        args = list(map(int, args))
        if action == "move":
            d.send(pointer, 1, struct.pack("<IIIII", ms(), args[0], args[1], width, height))  # motion_absolute
        elif action == "nudge":
            d.send(pointer, 0, struct.pack("<Iii", ms(), args[0] * 256, args[1] * 256))  # motion (wl_fixed)
        elif action == "wheel":
            # A wheel's notches: its source, the distance (15 a notch, as libinput's) and the steps.
            d.send(pointer, 5, struct.pack("<I", 0))  # axis_source: wheel
            d.send(pointer, 7, struct.pack("<IIii", ms(), 0, args[0] * 15 * 256, args[0]))  # axis_discrete, vertical
        elif action in ("press", "release"):
            d.send(pointer, 2, struct.pack("<III", ms(), args[0], action == "press"))  # button
        else:
            sys.exit(f"pointer.py: what's {action!r}?")
        d.send(pointer, 4)  # frame
        d.roundtrip()
        print("ok", flush=True)


main()
