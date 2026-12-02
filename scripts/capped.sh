#!/usr/bin/env bash
# Runs a command with a hard memory limit, so a verification or analysis
# tool that blows up (CBMC under Kani, a fuzzer, a perf run) is killed on
# its own instead of the machine's other processes.
#
#     scripts/capped.sh 6G cargo kani -p pw-input
#
# The limit is the first argument (a systemd size: 512M, 6G). With a
# systemd user session the command runs in a scope with MemoryMax and no
# swap; otherwise each process gets an address-space limit (ulimit -v),
# which is cruder but still keeps it from taking the machine.
set -euo pipefail

limit="${1:?usage: scripts/capped.sh <limit, e.g. 6G> <command...>}"
shift
[ $# -gt 0 ] || { echo "capped: no command" >&2; exit 2; }

session="$(systemctl --user is-system-running 2>/dev/null || true)"
if command -v systemd-run >/dev/null 2>&1 && { [ "$session" = running ] || [ "$session" = degraded ]; }; then
    exec systemd-run --user --scope --quiet --collect \
        -p MemoryMax="$limit" -p MemorySwapMax=0 -- "$@"
fi

kib() {
    local n="${1%[KMGTkmgt]}" unit="${1: -1}"
    case "$unit" in
        K|k) echo "$n" ;;
        M|m) echo $((n * 1024)) ;;
        G|g) echo $((n * 1024 * 1024)) ;;
        T|t) echo $((n * 1024 * 1024 * 1024)) ;;
        *) echo $((n / 1024)) ;;
    esac
}
echo "capped: no systemd user session; limiting address space per process to $limit" >&2
ulimit -v "$(kib "$limit")"
exec "$@"
