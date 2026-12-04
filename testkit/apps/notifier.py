#!/usr/bin/env python3
"""A GTK 4 window for testkit/tests/coexisting.rs that uses its session bus
as apps do: once shown, it shows a notification (org.freedesktop.Notifications)
and asks the file manager to show a file (org.freedesktop.FileManager1, a
desktop service the bridge forwards). It prints "shown: <id>", then
"action: <id> <key>" and "closed: <id> <reason>" as the signals come, and
"file manager: ok" or "file manager: <error>"."""

import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

app = Gtk.Application(application_id="org.waymore.NotifierTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def call(bus, name, path, iface, method, args, reply):
    return bus.call_sync(name, path, iface, method, args, GLib.VariantType(reply), Gio.DBusCallFlags.NONE, 5000, None)


def signal(_bus, _sender, _path, _iface, member, params):
    values = params.unpack()
    if member == "ActionInvoked":
        print(f"action: {values[0]} {values[1]}", flush=True)
    elif member == "NotificationClosed":
        print(f"closed: {values[0]} {values[1]}", flush=True)


def speak():
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    bus.signal_subscribe(None, "org.freedesktop.Notifications", None, "/org/freedesktop/Notifications", None, Gio.DBusSignalFlags.NONE, signal)
    notify = GLib.Variant("(susssasa{sv}i)", ("notifier", 0, "", "Backup done", "12 files", ["default", "Open"], {}, -1))
    (nid,) = call(bus, "org.freedesktop.Notifications", "/org/freedesktop/Notifications", "org.freedesktop.Notifications", "Notify", notify, "(u)").unpack()
    print(f"shown: {nid}", flush=True)
    try:
        show = GLib.Variant("(ass)", (["file:///tmp/report.txt"], ""))
        call(bus, "org.freedesktop.FileManager1", "/org/freedesktop/FileManager1", "org.freedesktop.FileManager1", "ShowItems", show, "()")
        print("file manager: ok", flush=True)
    except GLib.Error as e:
        print(f"file manager: {e.message}", flush=True)
    return False


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Notifier")
    window.set_default_size(320, 80)
    window.set_child(Gtk.Label(label="Notifier"))
    window.present()
    # Once its window is the bridge's client's (the notification is its app's).
    GLib.timeout_add(500, speak)


app.connect("activate", activate)
app.run([sys.argv[0]])
