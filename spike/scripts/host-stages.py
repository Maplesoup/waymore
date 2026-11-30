#!/usr/bin/env python3
"""Where the host spends its time per frame, from a trace-level host log.

    RUST_LOG=spike_host=trace,info spike-host ... >host.log 2>&1
    scripts/host-stages.py host.log

Prints median and p95 of capture, popup compositing and each encoder stage
(hash, scroll detection, XOR, zstd, keyframe candidate) over frames that
scrolled, then the changed rows, row runs and size of a sample of them.
Trace level also turns on the encoder's residual statistics, which cost a
pass over each delta, so total latency reads a little high.
"""
import re
import statistics
import sys

ANSI = re.compile(r"\x1b\[[0-9;]*m")
SCALE = {"ns": 1e-6, "µs": 1e-3, "ms": 1, "s": 1e3}
PAIR = r"(Some\(\(\d+, \d+\)\)|None)"


def ms(value):
    m = re.match(r"([\d.]+)(ns|µs|ms|s)", value)
    return float(m.group(1)) * SCALE[m.group(2)]


def median(xs):
    return f"{statistics.median(xs):.1f}" if xs else "-"


def p95(xs):
    return f"{sorted(xs)[int(len(xs) * 0.95)]:.1f}" if xs else "-"


def main():
    frames, capture, composite = [], [], []
    for line in open(sys.argv[1]):
        line = ANSI.sub("", line)
        if "encode stages" in line:
            f = {k: ms(v) for k, v in re.findall(r" (hash|detect|xor|compress|key)=([\d.]+(?:ns|µs|ms|s))", line)}
            f["rows"] = int(re.search(r"changed_rows=(\d+)", line).group(1))
            f["runs"] = len(re.findall(r"\(\d+, \d+, \d+, \d+\)", line))
            f["bytes"] = int(re.search(r"bytes=(\d+)", line).group(1))
            f["span"] = re.search(r"span=" + PAIR, line).group(1)
            f["cols"] = re.search(r"cols=" + PAIR, line).group(1)
            f["codec"] = re.search(r"codec=(Some\(\w+(?: \{ scroll: -?\d+ \})?\)|None)", line).group(1)
            frames.append(f)
        elif "commit captured" in line:
            capture.append(ms(re.search(r"capture=(\S+)", line).group(1)))
        elif "composited" in line:
            composite.append(ms(re.search(r"took=(\S+)", line).group(1)))
    scrolled = [f for f in frames if "Delta" in f["codec"] and "scroll: 0" not in f["codec"]]
    print(f"frames {len(frames)}, scroll deltas {len(scrolled)}")
    print(f"capture p50 {median(capture)} p95 {p95(capture)} ms, composite p50 {median(composite)} p95 {p95(composite)} ms")
    for stage in ["hash", "detect", "xor", "compress", "key"]:
        xs = [f.get(stage, 0) for f in scrolled]
        print(f"{stage:9s} p50 {median(xs)} p95 {p95(xs)} ms")
    print(
        f"scroll deltas: changed rows p50 {median([f['rows'] for f in scrolled])}, "
        f"runs p50 {median([f['runs'] for f in scrolled])}, bytes p50 {median([f['bytes'] for f in scrolled])}"
    )
    for f in scrolled[:: max(1, len(scrolled) // 12)]:
        print(f["codec"], f["bytes"], "rows", f["rows"], "runs", f["runs"], "span", f["span"], "cols", f["cols"])


if __name__ == "__main__":
    main()
