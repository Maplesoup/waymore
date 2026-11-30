#!/usr/bin/env python3
"""Where a scroll's latency goes, stage by stage, from host and viewer logs.

    RUST_LOG=spike_host=trace,info spike-host ... >host.log 2>&1
    RUST_LOG=spike_viewer=trace,info spike-viewer --headless --probe N --probe-scroll ... >viewer.log 2>&1
    scripts/scroll-stages.py host.log viewer.log [rows]

Host and viewer must run on the same machine (one clock). For each answered
scroll, slowest first, prints: total latency; viewer to host (network plus
netsim); host applied the input until the app committed a frame that includes
it; commit until the frame was sent; sent until the viewer read its first
datagram (network); read until the viewer's decode task took it (queueing in
the viewer); first to last symbol; and the frame's size, unacknowledged bytes
and congestion window when sent. Ends with the median of each stage.
"""
import datetime
import re
import statistics
import sys

ANSI = re.compile(r"\x1b\[[0-9;]*m")


def ms(line):
    return datetime.datetime.fromisoformat(line[:26]).timestamp() * 1000


def num(pattern, line):
    return int(re.search(pattern, line).group(1))


def main():
    host = [ANSI.sub("", l) for l in open(sys.argv[1])]
    viewer = [ANSI.sub("", l) for l in open(sys.argv[2])]
    rows = int(sys.argv[3]) if len(sys.argv) > 3 else 15
    sent, read, taken, last_sym, answered = {}, {}, {}, {}, []
    for l in viewer:
        if "input sent" in l and "scroll=true" in l:
            sent[num(r"seq=(\d+)", l)] = ms(l)
        elif "datagram in" in l:
            read.setdefault(num(r"seq=(\d+)", l), ms(l))
        elif re.search(r"net: symbol seq=", l):
            s = num(r"seq=(\d+)", l)
            taken.setdefault(s, ms(l))
            last_sym[s] = ms(l)
        elif "scroll answered" in l:
            m = re.search(r"input_seq=(\d+) frame=(\d+) latency=([\d.]+)(ms|µs|s)", l)
            scale = {"ms": 1, "µs": 0.001, "s": 1000}[m.group(4)]
            answered.append((int(m.group(1)), int(m.group(2)), float(m.group(3)) * scale))
    applied, captured, frames = {}, [], {}
    for l in host:
        if "input applied" in l:
            applied[num(r"seq=(\d+)", l)] = ms(l)
        elif "commit captured" in l:
            captured.append((ms(l), num(r"input_seq=(\d+)", l)))
        elif "frame sent" in l:
            frames[num(r" seq=(\d+)", l)] = (ms(l), num(r"bytes=(\d+)", l), num(r"in_flight=(\d+)", l), num(r"cwnd=(\d+)", l))

    names = ["total", "->host", "commit wait", "->sent", "network", "viewer queue", "symbols"]
    stages = {n: [] for n in names}
    out = []
    for seq, frame, total in answered:
        s0, a, f = sent.get(seq), applied.get(seq), frames.get(frame)
        cap = next((t for t, iseq in captured if iseq >= seq and t >= (a or 0)), None)
        vals = {
            "total": total,
            "->host": a - s0 if a and s0 else None,
            "commit wait": cap - a if cap and a else None,
            "->sent": f[0] - cap if f and cap else None,
            "network": read[frame] - f[0] if f and frame in read else None,
            "viewer queue": taken[frame] - read[frame] if frame in taken and frame in read else None,
            "symbols": last_sym[frame] - taken[frame] if frame in taken else None,
        }
        for n, v in vals.items():
            if v is not None:
                stages[n].append(v)
        cells = " | ".join(f"{vals[n]:6.0f}" if vals[n] is not None else "     ?" for n in names)
        extra = f"frame {frame} {f[1] / 1e3:.0f} KB, {f[2] / 1e3:.0f} KB unacked, cwnd {f[3] / 1e3:.0f} KB" if f else ""
        out.append((total, f"{seq:5d} | {cells} | {extra}"))
    print("input | " + " | ".join(f"{n:>6}" for n in names))
    for _, line in sorted(out, reverse=True)[:rows]:
        print(line)
    print("medians: " + ", ".join(f"{n} {statistics.median(v):.0f} ms" for n, v in stages.items() if v))


if __name__ == "__main__":
    main()
