#!/usr/bin/env python3
"""A scripted screen reader against one process's tree: times the queries a
screen reader makes (role, name, states, children, extents) on every node,
then asks one focusable node to take focus and times until the tree says it has.

    scripts/a11y-reader.py <pid of the viewer> [<pid of the app>]

With the app's pid, also compares the viewer's per-character geometry (the
geometry tier) with the app's own.
"""
import sys, time
import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi

pid = int(sys.argv[1])
desktop = Atspi.get_desktop(0)
app = None
for _ in range(50):
    for i in range(desktop.get_child_count()):
        a = desktop.get_child_at_index(i)
        if a is not None and a.get_process_id() == pid:
            app = a
    if app: break
    time.sleep(0.2)
if app is None:
    sys.exit(f"no app with pid {pid} on the bus")

samples, nodes, focusable = [], 0, []
def timed(f, *args):
    t = time.perf_counter(); r = f(*args); samples.append(time.perf_counter() - t); return r

def walk(acc, depth=0):
    global nodes
    nodes += 1
    role = timed(acc.get_role_name); name = timed(acc.get_name)
    states = timed(acc.get_state_set)
    try: timed(acc.get_extents, Atspi.CoordType.WINDOW)
    except Exception: pass
    if states.contains(Atspi.StateType.FOCUSABLE) and role in ("push button", "toggle button", "entry", "text"):
        focusable.append((acc, role, name))
    for i in range(timed(acc.get_child_count)):
        c = timed(acc.get_child_at_index, i)
        if c is not None: walk(c, depth + 1)

t0 = time.perf_counter()
walk(app)
walk_s = time.perf_counter() - t0
samples.sort()
pct = lambda p: samples[min(len(samples) - 1, int(len(samples) * p))] * 1000
print(f"tree: {nodes} nodes walked in {walk_s*1000:.0f} ms, {len(samples)} queries: "
      f"p50 {pct(.5):.3f} ms, p95 {pct(.95):.3f} ms, p99 {pct(.99):.3f} ms, max {samples[-1]*1000:.3f} ms")

# An action: click (the default action), then wait until the mirrored tree changes.
def snapshot(acc):
    out = []
    def go(a):
        out.append((a.get_role_name(), a.get_name(), tuple(sorted(int(x) for x in a.get_state_set().get_states()))))
        for i in range(a.get_child_count()):
            c = a.get_child_at_index(i)
            if c is not None: go(c)
    go(acc)
    return out

for acc, role, name in focusable:
    if role not in ("toggle button", "push button"): continue
    action = acc.get_action_iface()
    if action is None or action.get_n_actions() == 0: continue
    before = snapshot(app)
    t = time.perf_counter()
    action.do_action(0)
    while time.perf_counter() - t < 3:
        if snapshot(app) != before:
            print(f"action: click on {role} {name!r} showed in the tree after {(time.perf_counter()-t)*1000:.0f} ms"); break
        time.sleep(0.005)
    else:
        print(f"action: click on {role} {name!r}: no change within 3 s")
    break

# Text: what a screen reader reads from a text field, character and word.
def find_text(acc):
    try:
        role = acc.get_role_name()
    except Exception:
        return None
    if role in ("entry", "text", "terminal") and acc.get_text_iface() is not None:
        return acc
    for i in range(acc.get_child_count()):
        c = acc.get_child_at_index(i)
        found = c is not None and find_text(c)
        if found:
            return found
    return None

field = find_text(app)
if field is None:
    print("text: no text field in the tree")
else:
    count = Atspi.Text.get_character_count(field)
    caret = Atspi.Text.get_caret_offset(field)
    whole = Atspi.Text.get_text(field, 0, count)
    t = time.perf_counter()
    word = Atspi.Text.get_string_at_offset(field, max(caret - 1, 0), Atspi.TextGranularity.WORD)
    char = Atspi.Text.get_string_at_offset(field, max(caret - 1, 0), Atspi.TextGranularity.CHAR)
    took = (time.perf_counter() - t) * 1000
    print(f"text: {count} characters, caret at {caret}, text {whole[-40:]!r}")
    print(f"text: before the caret, character {char.content!r}, word {word.content!r} ({took:.2f} ms for both)")

# Geometry: per-character extents (caret tracking, magnifiers, "where am I").
# The viewer asks for them when the tree arrives and the app measures them,
# so give it a moment.
def app_by_pid(p):
    for i in range(desktop.get_child_count()):
        a = desktop.get_child_at_index(i)
        if a is not None and a.get_process_id() == p:
            return a
    return None

if field is not None and count:
    n = min(count, 120)
    deadline = time.time() + 5
    while time.time() < deadline and Atspi.Text.get_character_extents(field, 0, Atspi.CoordType.WINDOW).width <= 0:
        time.sleep(0.05)
    t = time.perf_counter()
    ext = [Atspi.Text.get_character_extents(field, i, Atspi.CoordType.WINDOW) for i in range(n)]
    took = (time.perf_counter() - t) * 1000 / n
    rel = [(e.x - ext[0].x, e.y - ext[0].y, e.width, e.height) for e in ext]
    print(f"geometry: {n} characters on the viewer, {took:.3f} ms a query; first: {rel[:6]}")
    if len(sys.argv) > 2:
        source = app_by_pid(int(sys.argv[2]))
        theirs = source and find_text(source)
        if not theirs:
            print("geometry: no text field in the app to compare with")
        else:
            src = [Atspi.Text.get_character_extents(theirs, i, Atspi.CoordType.WINDOW) for i in range(n)]
            chars = Atspi.Text.get_text(theirs, 0, n)
            # The viewer answers in its window's physical pixels, the app in
            # logical ones: the scale is the ratio of the longest distance.
            far = max(range(n), key=lambda i: src[i].x)
            scale = ext[far].x / src[far].x if src[far].x > 0 else 1.0
            # Line breaks differ on purpose (the bridge ends a line with its
            # break; toolkits put it on the next line).
            checked = [i for i in range(n) if chars[i] != "\n"]
            off = [max(abs(ext[i].x / scale - src[i].x), abs(ext[i].y / scale - src[i].y),
                       abs(ext[i].width / scale - src[i].width), abs(ext[i].height / scale - src[i].height)) for i in checked]
            print(f"geometry: at scale {scale:.2f}, largest difference from the app's own extents: {max(off):.2f} logical px "
                  f"({sum(1 for o in off if o <= 1)} of {len(checked)} characters within 1 px)")
