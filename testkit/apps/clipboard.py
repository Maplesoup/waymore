#!/usr/bin/env python3
"""A GTK 4 window for testkit/tests/coexisting.rs: once it's active (it has
the keyboard), it copies "copied in the session"; whenever the clipboard
changes to something else, it reads it and prints "pasted: <text>".

With --large it copies a 1 MiB text instead (LARGE below), and says what it
pastes by its length when that's long: "pasted: <n> bytes". With --text <t>
it copies <t>, and its title is "Clipboard <t>". With --primary all of it is
the primary selection's, not the clipboard's."""

import sys

import gi

gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk  # noqa: E402

# Mirrored in coexisting.rs (large_copy).
LARGE = ("0123456789abcdef" * 64 + "\n") * 1024
OURS = LARGE if "--large" in sys.argv else "copied in the session"
if "--text" in sys.argv:
    OURS = sys.argv[sys.argv.index("--text") + 1]
# Not unique on the session bus: tests run several at once.
app = Gtk.Application(application_id="org.waymore.ClipboardTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def activate(app):
    title = f"Clipboard {OURS}" if "--text" in sys.argv else "Clipboard"
    window = Gtk.ApplicationWindow(application=app, title=title)
    window.set_default_size(320, 200)
    window.set_child(Gtk.Label(label="Clipboard"))
    display = window.get_display()
    clipboard = display.get_primary_clipboard() if "--primary" in sys.argv else display.get_clipboard()
    copied = []

    def on_active(window, _):
        print(f"active: {window.is_active()}", flush=True)
        if window.is_active() and not copied:
            copied.append(True)
            clipboard.set_content(Gdk.ContentProvider.new_for_bytes("text/plain;charset=utf-8", GLib.Bytes.new(OURS.encode())))
            print("copied", flush=True)

    def on_read(clipboard, result):
        try:
            text = clipboard.read_text_finish(result)
        except GLib.Error as e:
            print(f"paste failed: {e.message}", flush=True)
            return
        if text and text != OURS:
            print(f"pasted: {len(text.encode())} bytes" if len(text) > 1000 else f"pasted: {text}", flush=True)

    def on_changed(clipboard):
        if not clipboard.is_local():
            clipboard.read_text_async(None, on_read)

    window.connect("notify::is-active", on_active)
    clipboard.connect("changed", on_changed)
    window.present()


app.connect("activate", activate)
app.run([sys.argv[0]])
