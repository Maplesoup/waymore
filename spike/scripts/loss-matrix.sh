#!/usr/bin/env bash
# Typing latency under packet loss, fast path off vs on, per direction.
# Unprivileged: uses spike-netsim on loopback. Run from anywhere after
# `cargo build --release` in spike/.
#
#   [CODEC=zstd|h264] scripts/loss-matrix.sh [rtt_ms] [loss_pct] [presses] [interval_ms]
set -euo pipefail

RTT=${1:-50}
LOSS=${2:-2}
PRESSES=${3:-200}
INTERVAL=${4:-150}
CODEC=${CODEC:-zstd}
BIN="$(cd "$(dirname "$0")/.." && pwd)/target/release"

cleanup() { pkill -x spike-netsim 2>/dev/null || true; pkill -x spike-host 2>/dev/null || true; }
trap cleanup EXIT
cleanup

for mode in off on; do
  flag=""
  [[ $mode == off ]] && flag="--no-fast-path"
  "$BIN/spike-host" --listen 127.0.0.1:4433 --codec "$CODEC" $flag -- foot >/dev/null 2>&1 &
  sleep 2
  for dir in up down both; do
    case $dir in
      up) loss_args=(--loss-up-pct "$LOSS" --loss-down-pct 0) ;;
      down) loss_args=(--loss-up-pct 0 --loss-down-pct "$LOSS") ;;
      both) loss_args=(--loss-pct "$LOSS") ;;
    esac
    "$BIN/spike-netsim" --listen 127.0.0.1:4434 --rtt-ms "$RTT" "${loss_args[@]}" 2>/dev/null &
    sleep 0.5
    result=$("$BIN/spike-viewer" --connect 127.0.0.1:4434 --headless $flag --probe "$PRESSES" \
      --probe-interval-ms "$INTERVAL" --stats-secs 3600 2>&1 | sed 's/\x1b\[[0-9;]*m//g' | grep -oE "probe: [0-9]+ samples.*" || echo "probe: failed")
    printf "%-4s rtt %3sms  loss %s%% %-4s  fast path %-3s  %s\n" "$CODEC" "$RTT" "$LOSS" "$dir" "$mode" "${result#probe: }"
    pkill -x spike-netsim || true
    sleep 0.5
  done
  pkill -x spike-host || true
  sleep 1
done
