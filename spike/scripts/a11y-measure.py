#!/usr/bin/env python3
"""Size and churn of a running app's accessibility tree, over AT-SPI.

    a11y-measure.py <app name substring> [--events SECONDS]

Walks the app's tree (up to 200,000 nodes or 120 s) and reports nodes, depth,
text, and an estimate of the serialised size: each node as JSON with its role,
name, description, states, bounds and (for text objects) its full text. Then,
with --events, counts accessibility events for that many seconds (drive the
app meanwhile, e.g. with spike-viewer --probe) and reports events per second
by type. Needs GObject introspection for Atspi (at-spi2-core).
"""
import argparse
import collections
import json
import threading
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib  # noqa: E402

MAX_NODES, MAX_SECS = 200_000, 120


def find_app(name):
    desktop = Atspi.get_desktop(0)
    for i in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(i)
        if app and name.lower() in (app.get_name() or "").lower():
            return app
    return None


def node_json(acc):
    record = {"role": acc.get_role_name(), "name": acc.get_name() or "", "description": acc.get_description() or ""}
    try:
        record["states"] = [s.value_nick for s in acc.get_state_set().get_states()]
    except Exception:
        record["states"] = []
    try:
        e = acc.get_extents(Atspi.CoordType.WINDOW)
        record["bounds"] = [e.x, e.y, e.width, e.height]
    except Exception:
        pass
    text_len = 0
    try:
        text = acc.get_text_iface()
        if text:
            text_len = text.get_character_count()
            record["text"] = text.get_text(0, min(text_len, 1_000_000))
    except Exception:
        pass
    return record, text_len


def walk(app):
    started = time.monotonic()
    nodes = depth_max = text_chars = name_chars = json_bytes = 0
    roles = collections.Counter()
    queue = collections.deque([(app, 0)])
    truncated = False
    while queue:
        if nodes >= MAX_NODES or time.monotonic() - started > MAX_SECS:
            truncated = True
            break
        acc, depth = queue.popleft()
        try:
            record, text_len = node_json(acc)
            count = acc.get_child_count()
        except Exception:
            continue
        nodes += 1
        depth_max = max(depth_max, depth)
        text_chars += text_len
        name_chars += len(record["name"])
        json_bytes += len(json.dumps(record))
        roles[record["role"]] += 1
        for i in range(min(count, 10_000)):
            try:
                child = acc.get_child_at_index(i)
            except Exception:
                child = None
            if child:
                queue.append((child, depth + 1))
    return {
        "nodes": nodes,
        "truncated": truncated,
        "max_depth": depth_max,
        "text_chars": text_chars,
        "name_chars": name_chars,
        "json_bytes": json_bytes,
        "walk_secs": round(time.monotonic() - started, 1),
        "top_roles": roles.most_common(6),
    }


def count_events(app_name, secs):
    counts = collections.Counter()

    def on_event(event):
        try:
            app = event.source.get_application()
            if app and app_name.lower() in (app.get_name() or "").lower():
                counts[event.type.split(":")[0] + ":" + event.type.split(":")[1]] += 1
        except Exception:
            pass

    listener = Atspi.EventListener.new(on_event)
    for kind in ("object:", "window:", "focus:"):
        listener.register(kind)
    loop = GLib.MainLoop()
    GLib.timeout_add(int(secs * 1000), loop.quit)
    threading.Thread(target=loop.run, daemon=True).start()
    time.sleep(secs + 0.5)
    return {k: round(v / secs, 1) for k, v in counts.most_common(8)}, sum(counts.values()) / secs


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("app")
    parser.add_argument("--events", type=float, default=0)
    args = parser.parse_args()
    Atspi.init()
    app = find_app(args.app)
    if not app:
        names = [Atspi.get_desktop(0).get_child_at_index(i).get_name() for i in range(Atspi.get_desktop(0).get_child_count())]
        raise SystemExit(f"no app matching {args.app!r}; apps on the bus: {names}")
    report = walk(app)
    print(json.dumps({"app": app.get_name(), **report}))
    if args.events:
        by_type, total = count_events(args.app, args.events)
        print(json.dumps({"events_per_sec": round(total, 1), "by_type": by_type}))


if __name__ == "__main__":
    main()
