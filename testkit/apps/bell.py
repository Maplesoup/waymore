#!/usr/bin/env python3
"""A GTK 4 window that rings the system bell once it's shown, for
testkit/tests/coexisting.rs: GTK rings it through xdg-system-bell, which
the bridge passes on. Prints "rang" when it has."""

import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

app = Gtk.Application(application_id="org.waymore.BellTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Bell")
    window.set_default_size(320, 200)

    def ring():
        window.get_surface().beep()
        print("rang", flush=True)
        return False

    window.connect("map", lambda w: GLib.timeout_add(500, ring))
    window.present()


app.connect("activate", activate)
app.run([sys.argv[0]])
