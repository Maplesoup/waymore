#!/usr/bin/env python3
"""A GTK 4 window that rings the system bell once it's shown, then every
700 ms (20 times), for testkit/tests/coexisting.rs: GTK rings it through
xdg-system-bell, which the bridge passes on. Prints "rang" each time. The
repeats give a watcher several flashes to see, since a 100 ms flash can be
replaced before a loaded host sends it on."""

import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

app = Gtk.Application(application_id="org.waymore.BellTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Bell")
    window.set_default_size(320, 200)

    rings = [0]

    def ring():
        window.get_surface().beep()
        print("rang", flush=True)
        rings[0] += 1
        return rings[0] < 20

    def first():
        ring()
        GLib.timeout_add(700, ring)
        return False

    window.connect("map", lambda w: GLib.timeout_add(500, first))
    window.present()


app.connect("activate", activate)
app.run([sys.argv[0]])
