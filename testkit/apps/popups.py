#!/usr/bin/env python3
"""A GTK 4 window that opens a popover menu (an xdg_popup with a grab) and a
dialog (a toplevel whose parent is the window) by itself, then makes the
popover wider once it's drawn (GTK moves it with xdg_popup.reposition;
it prints "widened" first), for
testkit/tests/popups.rs: no input needed. `--no-grab`: the popover takes no
grab (for checks on a real desktop, where a grab would take its keyboard);
`--no-dialog`: no dialog (a desktop may show it outside where the check
puts the window); `--magenta`: the popover's box all magenta (its text
too), for finding it on a screen."""

import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk  # noqa: E402

# Not unique on the session bus: tests run several at once.
app = Gtk.Application(application_id="org.waymore.PopupTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def activate(app):
    if "--magenta" in sys.argv:
        css = Gtk.CssProvider()
        css.load_from_string("popover > contents, popover > arrow { background: #ff00ff; color: #ff00ff; }")
        Gtk.StyleContext.add_provider_for_display(Gdk.Display.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
    window = Gtk.ApplicationWindow(application=app, title="Popups")
    window.set_default_size(320, 200)
    popover = Gtk.Popover(autohide="--no-grab" not in sys.argv)
    label = Gtk.Label(label="A popover menu")
    popover.set_child(label)
    button = Gtk.MenuButton(label="Menu", popover=popover, halign=Gtk.Align.CENTER, valign=Gtk.Align.START)
    window.set_child(button)
    window.present()

    def widen():
        label.set_label("A much wider popover menu than before")
        print("widened", flush=True)
        return GLib.SOURCE_REMOVE

    def drawn(_widget, _clock, ticks):
        # The second frame: the first is drawn (the popup is a window at
        # the host), so the wider size comes as new rules for it.
        ticks.append(1)
        if len(ticks) < 2:
            return GLib.SOURCE_CONTINUE
        GLib.timeout_add(300, widen)
        return GLib.SOURCE_REMOVE

    popover.connect("map", lambda p: p.add_tick_callback(drawn, []))

    def open_them():
        popover.popup()
        if "--no-dialog" in sys.argv:
            return GLib.SOURCE_REMOVE
        dialog = Gtk.Window(title="A dialog", transient_for=window)
        dialog.set_default_size(200, 100)
        dialog.set_child(Gtk.Label(label="Belongs to the window"))
        dialog.present()
        return GLib.SOURCE_REMOVE

    GLib.timeout_add(500, open_them)


app.connect("activate", activate)
app.run([sys.argv[0]])
