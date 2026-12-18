#!/usr/bin/env python3
"""Two GTK 4 windows for testkit/tests/coexisting.rs's drags: "Source"
drags the text "dragged from the session" (copy or move) with a 24x16
red icon whose hotspot is (4, 6), and prints
"drag-end delete=<bool>" (true when moved) or "drag-cancel <reason>";
"Target" takes dropped text and prints "dropped: <text>"; each prints
"pointer-in <title>" when the pointer comes in. `drag.py
PREFIX` puts PREFIX and a space before both titles (the desktop's own
copy of it, beside the session's). With DRAG_FILES set to a folder,
Source drags the files in it instead (a Gdk.FileList, as a file manager
drags them), and Target prints "dropped-files: <path>|<path>" for a list
of files dropped."""

import sys

import gi

gi.require_version("Gdk", "4.0")
gi.require_version("Gtk", "4.0")
import os  # noqa: E402

from gi.repository import Gdk, Gio, GLib, GObject, Gtk  # noqa: E402

TEXT = "dragged from the session"
PREFIX = sys.argv[1] + " " if len(sys.argv) > 1 else ""
app = Gtk.Application(application_id="org.waymore.DragTest", flags=Gio.ApplicationFlags.NON_UNIQUE)


def window(app, title, child):
    motion = Gtk.EventControllerMotion()
    motion.connect("enter", lambda *_: print(f"pointer-in {title}", flush=True))
    child.add_controller(motion)
    w = Gtk.ApplicationWindow(application=app, title=title)
    w.set_default_size(320, 200)
    w.set_child(child)
    w.present()
    return w


def activate(app):
    source = Gtk.Label(label="Source")
    drag = Gtk.DragSource(actions=Gdk.DragAction.COPY | Gdk.DragAction.MOVE)
    files = os.environ.get("DRAG_FILES")

    def prepare(*_):
        if not files:
            return Gdk.ContentProvider.new_for_value(TEXT)
        listed = [Gio.File.new_for_path(os.path.join(files, n)) for n in sorted(os.listdir(files))]
        value = GObject.Value(Gdk.FileList, Gdk.FileList.new_from_list(listed))
        return Gdk.ContentProvider.new_for_value(value)

    drag.connect("prepare", prepare)
    # Premultiplied BGRA: opaque red.
    red = Gdk.MemoryTexture.new(24, 16, Gdk.MemoryFormat.B8G8R8A8_PREMULTIPLIED, GLib.Bytes.new(b"\x00\x00\xff\xff" * 24 * 16), 24 * 4)
    drag.set_icon(red, 4, 6)
    drag.connect("drag-begin", lambda *_: print("drag-begin", flush=True))
    drag.connect("drag-end", lambda _s, _d, delete: print(f"drag-end delete={delete}", flush=True))
    drag.connect("drag-cancel", lambda _s, _d, reason: print(f"drag-cancel {reason.value_nick}", flush=True) or False)
    source.add_controller(drag)
    window(app, PREFIX + "Source", source)

    target = Gtk.Label(label="Target")
    drop = Gtk.DropTarget.new(GObject.TYPE_NONE, Gdk.DragAction.COPY | Gdk.DragAction.MOVE)
    drop.set_gtypes([Gdk.FileList, GObject.TYPE_STRING])

    def dropped(_target, value, _x, _y):
        if isinstance(value, Gdk.FileList):
            print("dropped-files: " + "|".join(f.get_path() or f.get_uri() for f in value.get_files()), flush=True)
        else:
            print(f"dropped: {value}", flush=True)
        return True

    drop.connect("drop", dropped)
    target.add_controller(drop)
    window(app, PREFIX + "Target", target)


app.connect("activate", activate)
app.run([sys.argv[0]])
