#!/usr/bin/env bash
# The perf gate (Stage 1): runs the in-process benchmarks
# (testkit/examples/perf.rs) a few times, takes each metric's best p95, and
# fails if any is more than 5% (and at least 1 µs, below which it's timer
# noise) over perf/baseline.txt. `--update` writes the
# baseline instead. Numbers only count from a quiet, dedicated machine: run
# it on the bare-metal perf runner, with a baseline made there.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release --locked -p pw-testkit --example perf
runs=${PW_PERF_RUNS:-3}
out=$(mktemp)
for _ in $(seq "$runs"); do
    scripts/capped.sh "${PW_PERF_MEMORY:-4G}" target/release/examples/perf
done | awk '{ if (!($1 in best) || $3 < best[$1]) best[$1] = $3 } END { for (m in best) printf "%s %.2f\n", m, best[m] }' | sort > "$out"

if [ "${1:-}" = --update ]; then
    {
        echo "# p95 in microseconds, best of $runs runs ($(uname -n), $(date -u +%Y-%m-%d)). Regenerate on the perf runner: scripts/perf.sh --update"
        cat "$out"
    } > perf/baseline.txt
    cat perf/baseline.txt
    rm "$out"
    exit 0
fi

status=0
while read -r metric p95; do
    base=$(awk -v m="$metric" '$1 == m { print $2 }' perf/baseline.txt)
    if [ -z "$base" ]; then
        echo "perf: $metric $p95 µs (no baseline)"
        continue
    fi
    verdict=$(awk -v now="$p95" -v base="$base" 'BEGIN { printf "%+.1f%%", (now - base) / base * 100; exit !(now > base * 1.05 && now - base > 1.0) }') && over=1 || over=0
    if [ "$over" = 1 ]; then
        echo "perf: $metric $p95 µs against $base: $verdict, over the 5% allowance"
        status=1
    else
        echo "perf: $metric $p95 µs against $base: $verdict"
    fi
done < "$out"
rm "$out"
exit $status
