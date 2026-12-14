#!/usr/bin/env python3
"""A mouse (and on KWin a keyboard) on a headless compositor, for tests:
headless compositors have none, and wtype only types where there's a
virtual keyboard. `pointer.py WIDTH HEIGHT` adds a virtual pointer on an
output WIDTH x HEIGHT (wlroots' zwlr_virtual_pointer_v1, or KWin's
org_kde_kwin_fake_input) and keeps it until stdin ends, doing a line of
stdin at a time, each answered by `ok` once the compositor has taken it:

- `move X Y`: to (X, Y) on the output;
- `nudge DX DY`: by (DX, DY), as a mouse moves (what a locked pointer's
  app hears);
- `wheel N`: N notches (positive: down, scrolling the content up);
- `press B`, `release B`: button B (evdev's: 272 left, 273 right);
- `keydown K`, `keyup K`: key K (evdev's), on KWin only.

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
    def bind(interface, version):
        new = d.new_id()
        payload = struct.pack("<I", globals_[interface]) + wire_string(interface) + struct.pack("<II", version, new)
        d.send(registry, 0, payload)  # wl_registry.bind
        return new

    def ms():
        return int(time.monotonic() * 1000) & 0xFFFFFFFF

    wlr = "zwlr_virtual_pointer_manager_v1"
    kde = "org_kde_kwin_fake_input"
    if wlr in globals_ and "wl_seat" in globals_:
        seat, manager = bind("wl_seat", 1), bind(wlr, 1)
        pointer = d.new_id()
        d.send(manager, 0, struct.pack("<II", seat, pointer))  # create_virtual_pointer

        def act(action, args):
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
                sys.exit(f"pointer.py: what's {action!r} with a wlroots pointer?")
            d.send(pointer, 4)  # frame

    elif kde in globals_:
        fake = bind(kde, 4)
        d.send(fake, 0, wire_string("waymore tests") + wire_string("a test's pointer"))  # authenticate

        def act(action, args):
            if action == "move":
                d.send(fake, 9, struct.pack("<ii", args[0] * 256, args[1] * 256))  # pointer_motion_absolute
            elif action == "nudge":
                d.send(fake, 1, struct.pack("<ii", args[0] * 256, args[1] * 256))  # pointer_motion
            elif action == "wheel":
                d.send(fake, 3, struct.pack("<Ii", 0, args[0] * 15 * 256))  # axis: vertical
            elif action in ("press", "release"):
                d.send(fake, 2, struct.pack("<II", args[0], action == "press"))  # button
            elif action in ("keydown", "keyup"):
                d.send(fake, 10, struct.pack("<II", args[0], action == "keydown"))  # keyboard_key
            else:
                sys.exit(f"pointer.py: what's {action!r}?")

    else:
        sys.exit(f"pointer.py: no {wlr} or {kde}")
    d.roundtrip()
    print("ready", flush=True)

    for line in sys.stdin:
        action, *args = line.split()
        act(action, list(map(int, args)))
        d.roundtrip()
        print("ok", flush=True)


main()
