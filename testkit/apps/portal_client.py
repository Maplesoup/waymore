#!/usr/bin/env python3
"""An app outside the host for testkit/tests/portal.rs: it shares its screen
and takes screenshots through the desktop's portal
(org.freedesktop.portal.ScreenCast and .Screenshot), as OBS, browsers and
calls do, knowing nothing of waymore. Each step waits for the one before:

  cast    CreateSession, SelectSources (windows and monitors), Start, then one
          picture of the stream through OpenPipeWireRemote's remote:
          "cast: started <node> <w>x<h>", "cast: got <bytes> <rrggbb>"
  cast2   the same, without reading: "cast2: started <node> <w>x<h>"
  shot    Screenshot: "shot: <uri>"
  shot2   Screenshot: "shot2: <uri>"

A step refused prints "<step>: refused <code>". Steps run as named in the
arguments (default: all four), then it prints "done"."""

import os
import subprocess
import sys

from gi.repository import Gio, GLib

PORTAL, PATH = "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop"
SCREENCAST, SCREENSHOT = "org.freedesktop.portal.ScreenCast", "org.freedesktop.portal.Screenshot"
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
loop = GLib.MainLoop()


def say(line):
    print(line, flush=True)


def request(iface, method, args, token, then, step):
    """Calls `method`, then `then(results)` with its Response's results."""
    sender = bus.get_unique_name()[1:].replace(".", "_")
    path = f"{PATH}/request/{sender}/{token}"

    def response(_bus, _sender, _path, _iface, _member, params):
        code, results = params.unpack()
        if code != 0:
            say(f"{step}: refused {code}")
            GLib.idle_add(next_step)
            return
        then(results)

    bus.signal_subscribe(PORTAL, "org.freedesktop.portal.Request", "Response", path, None, Gio.DBusSignalFlags.NONE, response)
    bus.call_sync(PORTAL, PATH, iface, method, args, None, Gio.DBusCallFlags.NONE, 120000, None)


def read(step, fd, node):
    """One picture of the stream, as BGRx, through the remote's fd."""
    out = os.path.join(os.environ.get("XDG_RUNTIME_DIR", "/tmp"), "portal-cast.raw")
    cmd = ["gst-launch-1.0", "-q", "pipewiresrc", f"fd={fd}", f"path={node}", "num-buffers=1", "!", "video/x-raw,format=BGRx", "!", "filesink", f"location={out}"]
    try:
        subprocess.run(cmd, pass_fds=[fd], timeout=30, check=True)
        with open(out, "rb") as f:
            data = f.read()
        say(f"{step}: got {len(data)} {data[2]:02x}{data[1]:02x}{data[0]:02x}")
    except Exception as e:  # noqa: BLE001
        say(f"{step}: no picture: {e}")


def cast(step, reading):
    state = {}

    def started(results):
        node, props = results["streams"][0]
        width, height = props["size"]
        say(f"{step}: started {node} {width}x{height}")
        if reading:
            args = GLib.Variant("(oa{sv})", (state["session"], {}))
            reply, fds = bus.call_with_unix_fd_list_sync(PORTAL, PATH, SCREENCAST, "OpenPipeWireRemote", args, GLib.VariantType("(h)"), Gio.DBusCallFlags.NONE, 5000, None, None)
            read(step, fds.get(reply.unpack()[0]), node)
        # Done with it: the session closes.
        bus.call_sync(PORTAL, state["session"], "org.freedesktop.portal.Session", "Close", None, None, Gio.DBusCallFlags.NONE, 5000, None)
        GLib.idle_add(next_step)

    def selected(_results):
        args = GLib.Variant("(osa{sv})", (state["session"], "", {"handle_token": GLib.Variant("s", f"{step}start")}))
        request(SCREENCAST, "Start", args, f"{step}start", started, step)

    def created(results):
        state["session"] = results["session_handle"]
        options = {"handle_token": GLib.Variant("s", f"{step}select"), "types": GLib.Variant("u", 1 | 2)}
        request(SCREENCAST, "SelectSources", GLib.Variant("(oa{sv})", (state["session"], options)), f"{step}select", selected, step)

    options = {"handle_token": GLib.Variant("s", f"{step}create"), "session_handle_token": GLib.Variant("s", f"{step}session")}
    request(SCREENCAST, "CreateSession", GLib.Variant("(a{sv})", (options,)), f"{step}create", created, step)


def shot(step):
    def taken(results):
        say(f"{step}: {results['uri']}")
        GLib.idle_add(next_step)

    options = {"handle_token": GLib.Variant("s", step), "interactive": GLib.Variant("b", True)}
    request(SCREENSHOT, "Screenshot", GLib.Variant("(sa{sv})", ("", options)), step, taken, step)


STEPS = {"cast": lambda: cast("cast", True), "cast2": lambda: cast("cast2", False), "shot": lambda: shot("shot"), "shot2": lambda: shot("shot2")}
queue = sys.argv[1:] or list(STEPS)


def next_step():
    if not queue:
        say("done")
        loop.quit()
        return False
    STEPS[queue.pop(0)]()
    return False


types = bus.call_sync(PORTAL, PATH, "org.freedesktop.DBus.Properties", "Get", GLib.Variant("(ss)", (SCREENCAST, "AvailableSourceTypes")), None, Gio.DBusCallFlags.NONE, 5000, None).unpack()[0]
say(f"source types: {types}")
GLib.idle_add(next_step)
loop.run()
