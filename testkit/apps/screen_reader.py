#!/usr/bin/env python3
"""A scripted screen reader standing in for Orca, for
testkit/tests/coexisting.rs: on a test's own bus (DBUS_SESSION_BUS_ADDRESS,
also AT_SPI_BUS_ADDRESS), it plays the accessibility bus launcher's part
(org.a11y.Bus: the bus's address, and IsEnabled and ScreenReaderEnabled
true, which is what tells apps and the viewer's AccessKit a screen reader
runs), then listens as Orca does, printing one line per event:

    window: <name>                       a frame showed (by its name)
    focus: <role> <name>                 an object took the keyboard focus
    caret: <offset> in <role>            the text cursor moved
    inserted: <text>                     text was inserted (key echo)
    text: <whole text> in <role>         the focused text's contents after it

It prints "ready" once it owns the launcher's name and listens, and with
--tree <window name> (or part of it) prints the frame's tree ("node: <role>
<name>") once it shows. With --press <name> too, it does the action of the
first control of that name in the frame, once it's there, as a user does
through Orca, saying "pressed: <role> <name>" as it does.
"""

import sys

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, Gio, GLib  # noqa: E402

LAUNCHER = """
<node>
  <interface name="org.a11y.Bus">
    <method name="GetAddress"><arg type="s" direction="out"/></method>
  </interface>
  <interface name="org.a11y.Status">
    <property name="IsEnabled" type="b" access="readwrite"/>
    <property name="ScreenReaderEnabled" type="b" access="readwrite"/>
  </interface>
</node>
"""

address = GLib.getenv("AT_SPI_BUS_ADDRESS") or GLib.getenv("DBUS_SESSION_BUS_ADDRESS")
tree_of = sys.argv[sys.argv.index("--tree") + 1] if "--tree" in sys.argv else None
press = sys.argv[sys.argv.index("--press") + 1] if "--press" in sys.argv else None
shown = set()
pressed = False


def say(line):
    print(line, flush=True)


def call(conn, sender, path, interface, method, params, invocation):
    if method == "GetAddress":
        invocation.return_value(GLib.Variant("(s)", (address,)))


def get(conn, sender, path, interface, name):
    return GLib.Variant("b", True)


def name(acc):
    try:
        return acc.get_name() or ""
    except GLib.Error:
        return ""


def role(acc):
    try:
        return acc.get_role_name()
    except GLib.Error:
        return "?"


def tree(acc, depth=0):
    say(f"node: {'  ' * depth}{role(acc)} {name(acc)}".rstrip())
    for i in range(acc.get_child_count()):
        child = acc.get_child_at_index(i)
        if child is not None:
            tree(child, depth + 1)


def control(acc, wanted):
    """The first control named `wanted` under `acc` that can act."""
    if name(acc) == wanted and acc.get_action_iface() is not None:
        return acc
    for i in range(acc.get_child_count()):
        child = acc.get_child_at_index(i)
        found = control(child, wanted) if child is not None else None
        if found is not None:
            return found
    return None


def look_for_windows():
    """Frames the viewer shows, as Orca finds them on the desktop."""
    global pressed
    desktop = Atspi.get_desktop(0)
    for i in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(i)
        if app is None:
            continue
        for j in range(app.get_child_count()):
            frame = app.get_child_at_index(j)
            if frame is None or not name(frame):
                continue
            mine = tree_of is not None and tree_of in name(frame)
            # Announced before anything's pressed: pressing can close it.
            if name(frame) not in shown:
                shown.add(name(frame))
                say(f"window: {name(frame)}")
                if mine:
                    tree(frame)
            if press and mine and not pressed:
                target = control(frame, press)
                if target is not None:
                    # Said first: the press closes the prompt, and the
                    # reply can come late.
                    say(f"pressed: {role(target)} {name(target)}")
                    pressed = True
                    try:
                        Atspi.Action.do_action(target, 0)
                    except GLib.Error as e:
                        say(f"press failed: {e.message}")
    return True


def text_of(acc):
    text = acc.get_text_iface() if hasattr(acc, "get_text_iface") else None
    if text is None:
        return None
    return Atspi.Text.get_text(acc, 0, Atspi.Text.get_character_count(acc))


def on_event(event):
    source = event.source
    if event.type.startswith("object:state-changed:focused"):
        if event.detail1:
            say(f"focus: {role(source)} {name(source)}".rstrip())
    elif event.type.startswith("object:text-caret-moved"):
        say(f"caret: {event.detail1} in {role(source)}")
    elif event.type.startswith("object:text-changed:insert"):
        inserted = event.any_data if isinstance(event.any_data, str) else ""
        say(f"inserted: {inserted}")
        whole = text_of(source)
        if whole is not None:
            say(f"text: {whole} in {role(source)}")


def owned(conn, _name):
    listener = Atspi.EventListener.new(on_event)
    for kind in ["object:state-changed:focused", "object:text-caret-moved", "object:text-changed:insert"]:
        listener.register(kind)
    GLib.timeout_add(250, look_for_windows)
    say("ready")


bus = Gio.DBusConnection.new_for_address_sync(
    GLib.getenv("DBUS_SESSION_BUS_ADDRESS"),
    Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
    None,
    None,
)
info = Gio.DBusNodeInfo.new_for_xml(LAUNCHER)
for interface in info.interfaces:
    bus.register_object("/org/a11y/bus", interface, call, get, None)
Gio.bus_own_name_on_connection(bus, "org.a11y.Bus", Gio.BusNameOwnerFlags.NONE, owned, None)
GLib.MainLoop().run()
