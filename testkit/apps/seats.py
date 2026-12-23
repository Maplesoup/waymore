#!/usr/bin/env python3
"""Two foot terminals, "Seat A" and "Seat B" (foot binds every seat, even
ones added later), for testkit/tests/parity.rs. Each runs a shell reading
lines into a file; this prints each line read as "<title>: <line>", so a test
can check what two people typing at once reached each."""

import os
import subprocess
import sys
import time

def run(no_ime=()):
    """The terminals; those titled in `no_ime` turn foot's input method
    off (its private mode 737769), so they take keys, no text input."""
    out = os.environ.get("XDG_RUNTIME_DIR", "/tmp")
    files = {}
    terminals = []
    for title in ["Seat A", "Seat B"]:
        path = os.path.join(out, title.replace(" ", "-") + ".lines")
        open(path, "w").close()
        files[title] = path
        reader = 'while IFS= read -r l; do printf "%s\\n" "$l" >> "$0"; done'
        if title in no_ime:
            reader = "printf '\\033[?737769l'; " + reader
        terminals.append(
            subprocess.Popen(
                ["foot", "-c", "/dev/null", "--app-id", "org.waymore.SeatsTest", "--title", title, "sh", "-c", reader, path]
            )
        )

    seen = {title: 0 for title in files}
    while all(t.poll() is None for t in terminals):
        for title, path in files.items():
            with open(path) as f:
                lines = f.read().splitlines()
            for line in lines[seen[title]:]:
                print(f"{title}: {line}", flush=True)
            seen[title] = len(lines)
        time.sleep(0.05)
    sys.exit(0)


if __name__ == "__main__":
    run()
