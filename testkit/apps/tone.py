#!/usr/bin/env python3
"""A GTK 4 window for testkit/tests/coexisting.rs that plays a tone the way
browsers do, from a helper process: once its window is up, it writes 30 s of
440 Hz to a WAV file and plays it with pw-play, a child process with no
window of its own. The bridge should count the sound as this app's."""

import math
import os
import struct
import subprocess
import sys
import wave

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

RATE = 48000
# Not unique on the session bus: tests run several at once.
app = Gtk.Application(application_id="org.waymore.ToneTest", flags=Gio.ApplicationFlags.NON_UNIQUE)
player = []


def tone(path):
    frames = b"".join(struct.pack("<h", int(12000 * math.sin(2 * math.pi * 440 * i / RATE))) for i in range(RATE))
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes(frames * 30)


def play():
    path = os.path.join(os.environ.get("XDG_RUNTIME_DIR", "/tmp"), "tone.wav")
    tone(path)
    player.append(subprocess.Popen(["pw-play", path]))
    print("playing", flush=True)
    return False


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Tone")
    window.set_default_size(320, 200)
    window.set_child(Gtk.Label(label="Tone"))
    window.present()
    GLib.timeout_add(500, play)


app.connect("activate", activate)
try:
    app.run([sys.argv[0]])
finally:
    for p in player:
        p.kill()
