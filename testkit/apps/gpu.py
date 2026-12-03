#!/usr/bin/env python3
"""A GTK 4 window drawn on the GPU (GSK's GL renderer) for
testkit/tests/coexisting.rs: one flat colour, rgb(200, 30, 90), so the test
can check the pixels the host read off the GPU."""

import os
import sys

os.environ.setdefault("GSK_RENDERER", "ngl")

import gi  # noqa: E402

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, Gtk  # noqa: E402

# Not unique on the session bus: tests run several at once.
app = Gtk.Application(application_id="org.waymore.GpuTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="GPU")
    window.set_default_size(320, 200)
    css = Gtk.CssProvider()
    css.load_from_string("window, window * { background: rgb(200, 30, 90); }")
    Gtk.StyleContext.add_provider_for_display(window.get_display(), css, Gtk.STYLE_PROVIDER_PRIORITY_USER)
    window.present()


app.connect("activate", activate)
app.run([sys.argv[0]])
