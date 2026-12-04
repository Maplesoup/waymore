#!/usr/bin/env python3
"""A GTK 4 window for testkit/tests/parity.rs that binds a global shortcut
through the desktop portal (org.freedesktop.portal.GlobalShortcuts), as
Chromium, OBS and Discord do: it prints "bound: <trigger description>" once
bound and "activated: <id>" each time the shortcut is pressed."""

import sys
import time

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

app = Gtk.Application(application_id="org.waymore.ShortcutTest", flags=Gio.ApplicationFlags.NON_UNIQUE)
PORTAL, PATH = "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop"
SHORTCUTS = "org.freedesktop.portal.GlobalShortcuts"


def request(bus, method, args, token, then):
    sender = bus.get_unique_name()[1:].replace(".", "_")
    path = f"{PATH}/request/{sender}/{token}"

    def response(_bus, _sender, _path, _iface, _member, params):
        code, results = params.unpack()
        then(code, results)

    bus.signal_subscribe(PORTAL, "org.freedesktop.portal.Request", "Response", path, None, Gio.DBusSignalFlags.NONE, response)
    bus.call_sync(PORTAL, PATH, SHORTCUTS, method, args, None, Gio.DBusCallFlags.NONE, 5000, None)


def start():
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    # The portal may come a moment after the app (the bridge holds it once the desktop has one).
    for _ in range(100):
        owned = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", GLib.Variant("(s)", (PORTAL,)), GLib.VariantType("(b)"), Gio.DBusCallFlags.NONE, 1000, None).unpack()[0]
        if owned:
            break
        time.sleep(0.05)

    def activated(_bus, _sender, _path, _iface, _member, params):
        print(f"activated: {params.unpack()[1]}", flush=True)

    bus.signal_subscribe(PORTAL, SHORTCUTS, "Activated", PATH, None, Gio.DBusSignalFlags.NONE, activated)

    def bound(code, results):
        for shortcut_id, props in results.get("shortcuts", []):
            print(f"bound: {props.get('trigger_description', '')}", flush=True)

    def created(code, results):
        session = results["session_handle"]
        shortcuts = [("talk", {"description": GLib.Variant("s", "Push to talk"), "preferred_trigger": GLib.Variant("s", "CTRL+ALT+k")})]
        args = GLib.Variant("(oa(sa{sv})sa{sv})", (session, shortcuts, "", {"handle_token": GLib.Variant("s", "bind1")}))
        request(bus, "BindShortcuts", args, "bind1", bound)

    options = {"handle_token": GLib.Variant("s", "create1"), "session_handle_token": GLib.Variant("s", "session1")}
    request(bus, "CreateSession", GLib.Variant("(a{sv})", (options,)), "create1", created)
    return False


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Shortcuts")
    window.set_default_size(320, 80)
    window.set_child(Gtk.Label(label="Shortcuts"))
    window.present()
    GLib.timeout_add(500, start)


app.connect("activate", activate)
app.run([sys.argv[0]])
