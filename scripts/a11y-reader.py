#!/usr/bin/env python3
"""A scripted screen reader against one process's tree: times the queries a
screen reader makes (role, name, states, children, extents) on every node,
then asks one focusable node to take focus and times until the tree says it has.

    scripts/a11y-reader.py <pid of the viewer>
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
