#!/usr/bin/env python3
"""A GTK 4 window for testkit/tests/coexisting.rs that uses its session bus
as apps do: once shown, it shows a notification (org.freedesktop.Notifications)
and asks the file manager to show a file (org.freedesktop.FileManager1, a
desktop service the bridge forwards). It prints "shown: <id>", then
"action: <id> <key>" and "closed: <id> <reason>" as the signals come, and
"file manager: ok" or "file manager: <error>". Once the first is clicked,
it shows another as GLib's GNotification does in a sandbox, through the
notification portal (org.freedesktop.portal.Notification), and prints
"portal action: <target>" when that one is clicked."""

import os
import sys
import time

# As in a sandbox: GLib sends notifications through the portal.
os.environ["GIO_USE_PORTALS"] = "1"

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

# Unique, as apps are: it owns its app id on the bus, where the portal activates its actions.
app = Gtk.Application(application_id="org.waymore.NotifierTest")


def call(bus, name, path, iface, method, args, reply):
    return bus.call_sync(name, path, iface, method, args, GLib.VariantType(reply), Gio.DBusCallFlags.NONE, 5000, None)


sent = []


def portal_notification():
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    portal = "org.freedesktop.portal.Desktop"
    for _ in range(100):
        owned = call(bus, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", GLib.Variant("(s)", (portal,)), "(b)").unpack()[0]
        if owned:
            break
        time.sleep(0.05)
    n = Gio.Notification.new("Upload done")
    n.set_body("3 files")
    n.set_default_action_and_target("app.opened", GLib.Variant("s", "report"))
    app.send_notification("upload", n)
    print("portal notification sent", flush=True)
    return False


def signal(_bus, _sender, _path, _iface, member, params):
    values = params.unpack()
    if member == "ActionInvoked":
        print(f"action: {values[0]} {values[1]}", flush=True)
        if not sent:
            sent.append(True)
            GLib.idle_add(portal_notification)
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


def opened(_action, target):
    print(f"portal action: {target.unpack()}", flush=True)


def activate(app):
    action = Gio.SimpleAction.new("opened", GLib.VariantType("s"))
    action.connect("activate", opened)
    app.add_action(action)
    window = Gtk.ApplicationWindow(application=app, title="Notifier")
    window.set_default_size(320, 80)
    window.set_child(Gtk.Label(label="Notifier"))
    window.present()
    # Once its window is the bridge's client's (the notification is its app's).
    GLib.timeout_add(500, speak)


app.connect("activate", activate)
app.run([sys.argv[0]])
