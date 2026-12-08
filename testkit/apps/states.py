#!/usr/bin/env python3
"""A GTK 4 window that asks for window states one after another, for
testkit/tests/coexisting.rs: fullscreen once shown, out of fullscreen once
it is, then maximized. Prints "fullscreened <bool>" and "maximized <bool>"
as GTK hears the compositor (the bridge, and through it the viewer)."""

import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

app = Gtk.Application(application_id="org.waymore.StatesTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="States")
    window.set_default_size(320, 200)
    step = {"left": False}

    def fullscreened(w, _):
        on = w.is_fullscreen()
        print(f"fullscreened {on}", flush=True)
        if on:
            GLib.idle_add(w.unfullscreen)
        elif not step["left"]:
            step["left"] = True
            GLib.idle_add(w.maximize)

    window.connect("notify::fullscreened", fullscreened)
    window.connect("notify::maximized", lambda w, _: print(f"maximized {w.is_maximized()}", flush=True))
    window.connect("map", lambda w: GLib.timeout_add(200, lambda: w.fullscreen() and False))
    window.present()


app.connect("activate", activate)
app.run([sys.argv[0]])
