#!/usr/bin/env python3
"""A GTK 4 window for testkit/tests/parity.rs that shares a window through
the desktop portal (org.freedesktop.portal.ScreenCast), as Zoom, OBS and
browsers do: CreateSession, SelectSources, Start (the user picks the
window), then reads one picture of the stream named in Start's response
with GStreamer's pipewiresrc, through the PipeWire remote
OpenPipeWireRemote gives. It prints "started: <node> <width>x<height>",
then "got: <bytes> <rrggbb of the first pixel>", or "refused: <code>".
Once it has a picture it asks again (for the user to refuse)."""

import os
import subprocess
import sys
import threading
import time

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

app = Gtk.Application(application_id="org.waymore.CastTest", flags=Gio.ApplicationFlags.NON_UNIQUE)
PORTAL, PATH = "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop"
SCREENCAST = "org.freedesktop.portal.ScreenCast"


def request(bus, method, args, token, then):
    sender = bus.get_unique_name()[1:].replace(".", "_")
    path = f"{PATH}/request/{sender}/{token}"

    def response(_bus, _sender, _path, _iface, _member, params):
        code, results = params.unpack()
        if code != 0:
            print(f"refused: {code}", flush=True)
            return
        then(results)

    bus.signal_subscribe(PORTAL, "org.freedesktop.portal.Request", "Response", path, None, Gio.DBusSignalFlags.NONE, response)
    bus.call_sync(PORTAL, PATH, SCREENCAST, method, args, None, Gio.DBusCallFlags.NONE, 5000, None)


def read(fd, node):
    """One picture of the stream, as BGRx, through the remote's fd."""
    out = os.path.join(os.environ.get("XDG_RUNTIME_DIR", "/tmp"), "cast.raw")
    cmd = ["gst-launch-1.0", "-q", "pipewiresrc", f"fd={fd}", f"path={node}", "num-buffers=1", "!", "video/x-raw,format=BGRx", "!", "filesink", f"location={out}"]
    try:
        subprocess.run(cmd, pass_fds=[fd], timeout=30, check=True)
        with open(out, "rb") as f:
            data = f.read()
        print(f"got: {len(data)} {data[2]:02x}{data[1]:02x}{data[0]:02x}", flush=True)
        GLib.idle_add(cast, 2)
    except Exception as e:  # noqa: BLE001
        print(f"no picture: {e}", flush=True)


def start():
    for _ in range(100):
        owned = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", GLib.Variant("(s)", (PORTAL,)), GLib.VariantType("(b)"), Gio.DBusCallFlags.NONE, 1000, None).unpack()[0]
        if owned:
            break
        time.sleep(0.05)
    types = bus.call_sync(PORTAL, PATH, "org.freedesktop.DBus.Properties", "Get", GLib.Variant("(ss)", (SCREENCAST, "AvailableSourceTypes")), None, Gio.DBusCallFlags.NONE, 5000, None).unpack()[0]
    print(f"source types: {types}", flush=True)
    return cast(1)


def cast(n):
    """Shares a window: session `n`'s requests, each its own token."""

    def started(results):
        session = state["session"]
        node, props = results["streams"][0]
        width, height = props["size"]
        print(f"started: {node} {width}x{height}", flush=True)
        args = GLib.Variant("(oa{sv})", (session, {}))
        reply, fds = bus.call_with_unix_fd_list_sync(PORTAL, PATH, SCREENCAST, "OpenPipeWireRemote", args, GLib.VariantType("(h)"), Gio.DBusCallFlags.NONE, 5000, None, None)
        fd = fds.get(reply.unpack()[0])
        threading.Thread(target=read, args=(fd, node), daemon=True).start()

    def selected(_results):
        args = GLib.Variant("(osa{sv})", (state["session"], "", {"handle_token": GLib.Variant("s", f"start{n}")}))
        request(bus, "Start", args, f"start{n}", started)

    def created(results):
        state["session"] = results["session_handle"]
        options = {"handle_token": GLib.Variant("s", f"select{n}"), "types": GLib.Variant("u", 2)}
        request(bus, "SelectSources", GLib.Variant("(oa{sv})", (state["session"], options)), f"select{n}", selected)

    state = {}
    options = {"handle_token": GLib.Variant("s", f"create{n}"), "session_handle_token": GLib.Variant("s", f"session{n}")}
    request(bus, "CreateSession", GLib.Variant("(a{sv})", (options,)), f"create{n}", created)
    return False


def activate(app):
    window = Gtk.ApplicationWindow(application=app, title="Cast")
    window.set_default_size(320, 80)
    window.set_child(Gtk.Label(label="Cast"))
    window.present()
    GLib.timeout_add(500, start)


bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
app.connect("activate", activate)
app.run([sys.argv[0]])
