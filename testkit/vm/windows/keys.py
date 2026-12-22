"""The keys table (keys.txt) as input steps, and the keys example's output
checked against it (scripts/windows-vm.sh keys).

    python3 keys.py steps keys.txt          # input.ps1's steps, a line each
    python3 keys.py check keys.txt < log    # exit 1 and say where, if wrong
"""

import sys

# Scan codes of modifiers: their own presses come before the key's.
MODIFIER_CODES = {
    "1d": "ControlLeft", "e01d": "ControlRight", "2a": "ShiftLeft", "36": "ShiftRight",
    "38": "AltLeft", "e038": "AltRight", "e05b": "MetaLeft", "e05c": "MetaRight",
}


def rows(path):
    """(kind, data, line number): ("lock", "numlock on"), ("layout", "00000407"),
    ("table", "KeyY=z,Z ...": keys the viewer's layout table, decision 23,
    should have) or ("key", (held, key, expected, text))."""
    for n, line in enumerate(open(path, encoding="utf-8"), 1):
        line = line.split("  #")[0].rstrip("\n")
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        words = line.split()
        if words[0] in ("lock", "layout", "table"):
            yield words[0], " ".join(words[1:]), n
            continue
        scans = words[0].split("+")
        expected = words[1:5]
        text = None
        if len(words) > 5:
            text = "" if words[5] == "notext" else words[6] if words[5] == "text" else None
        yield "key", (scans[:-1], scans[-1], expected, text), n


def steps(path):
    for kind, data, _ in rows(path):
        if kind == "table":
            continue
        if kind in ("lock", "layout"):
            print(f"{kind} {data}")
            print("sleep 300" if kind == "layout" else "sleep 100")
            continue
        held, key, _, _ = data
        for h in held:
            print(f"press {h}")
        print(f"tap {key}")
        for h in reversed(held):
            print(f"release {h}")
        print("sleep 30")


def check(path):
    name = path.rsplit("/", 1)[-1]
    lines = [line.rstrip("\n") for line in sys.stdin if line.strip()]
    # Layout tables (decision 23) aren't keys: a table row needs one of them
    # to have its keys so.
    tables = [set(line.split(": ", 1)[-1].split()) for line in lines if line.startswith("layout ")]
    events = [line.split(" ", 1) for line in lines if not line.startswith("layout ")]
    i, wrong = 0, 0
    for kind, data, n in rows(path):
        if kind == "layout":
            continue
        if kind == "table":
            if not any(set(data.split()) <= table for table in tables):
                print(f"{name}:{n}: no layout table had {data}; got {[' '.join(sorted(t)) for t in tables]}")
                wrong += 1
            continue
        if kind == "lock":
            # The lock key's own press, if one was needed.
            while i < len(events) and events[i][0] == "key" and events[i][1].split()[0] in ("NumLock", "CapsLock"):
                i += 1
            continue
        held, _, expected, text = data
        skip = {MODIFIER_CODES[h] for h in held if h in MODIFIER_CODES}
        if "e038" in held:
            skip.add("ControlLeft")  # AltGr: Windows presses Control with it
        typed = []
        while i < len(events) and (events[i][0] == "text" or events[i][1].split()[0] in skip):
            i += 1
        if i == len(events):
            print(f"{name}:{n}: nothing came for {' '.join(expected)}")
            return 1
        got = events[i][1].split()
        i += 1
        while i < len(events) and events[i][0] == "text":
            typed.append(events[i][1])
            i += 1
        if got != expected:
            print(f"{name}:{n}: expected {' '.join(expected)}, got {' '.join(got)}")
            wrong += 1
        if text is not None and typed != ([text] if text else []):
            print(f"{name}:{n}: expected text {text or '(none)'!r}, got {typed}")
            wrong += 1
    total = sum(1 for kind, _, _ in rows(path) if kind == "key")
    print(f"keys: {total - wrong} of {total} rows as expected" if not wrong else f"keys: {wrong} wrong")
    return 1 if wrong else 0


if __name__ == "__main__":
    if sys.argv[1] == "steps":
        steps(sys.argv[2])
    else:
        sys.exit(check(sys.argv[2]))
