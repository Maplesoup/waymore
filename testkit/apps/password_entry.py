#!/usr/bin/env python3
"""A GTK 4 window with one password entry, focused, for
testkit/tests/parity.rs: it prints "length: <n>" whenever its text changes
(never the text), so a test can check typing reached it."""

import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, Gtk  # noqa: E402

# Not unique on the session bus: tests run several at once.
app = Gtk.Application(application_id="org.waymore.PasswordTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Password")
    window.set_default_size(320, 80)
    entry = Gtk.PasswordEntry()
    entry.connect("changed", lambda e: print(f"length: {len(e.get_text())}", flush=True))
    window.set_child(entry)
    window.present()
    entry.grab_focus()


app.connect("activate", activate)
app.run([sys.argv[0]])
