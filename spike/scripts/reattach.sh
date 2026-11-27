#!/usr/bin/env bash
# Reattach to first full frame: one viewer attaches N times in a row to a host
# running a 1280x800 window (an idle terminal full of highlighted code, a
# scrolling log, or a playing video), each time until the window has a decoded frame. "warm" keeps
# the viewer's TLS session ticket and address token between attaches (a viewer
# reconnecting after a network drop); "cold" starts afresh each time (a newly
# started viewer). Unprivileged (spike-netsim); RTT 0 connects directly.
#
#   [WORKLOAD=text|scroll|video] [CODECS="zstd h264"] [MODES="cold warm"] [LOSS=0] [HOST_FLAGS=...] scripts/reattach.sh [rtts="0 50 150"] [attaches=20]
set -euo pipefail

RTTS=${1:-0 50 150}
COUNT=${2:-20}
CODECS=${CODECS:-zstd h264}
MODES=${MODES:-cold warm}
LOSS=${LOSS:-0}
HOST_FLAGS=${HOST_FLAGS:-}
WORKLOAD=${WORKLOAD:-text}
DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$DIR/target/release"
VIDEO=${VIDEO:-/usr/share/omarchy/themes/matte-black/backgrounds/intros/0-ship-at-sea.mp4}
case $WORKLOAD in
  text) app=(foot "$DIR/scripts/static-text.sh") ;;
  scroll) app=(foot "$DIR/scripts/scroll-text.sh") ;;
  video) app=(mpv --vo=wlshm --no-audio --loop=inf --no-osc --really-quiet "$VIDEO") ;;
  *) echo "unknown workload $WORKLOAD" >&2; exit 1 ;;
esac

stop_all() { pkill -x spike-viewer 2>/dev/null || true; pkill -x spike-netsim 2>/dev/null || true; pkill -x spike-host 2>/dev/null || true; pkill -x mpv 2>/dev/null || true; }
trap stop_all EXIT
stop_all

for codec in $CODECS; do
  for rtt in $RTTS; do
    # A fresh host per RTT: it remembers each viewer address's last RTT, and
    # netsim and direct connections share an address.
    # shellcheck disable=SC2086
    "$BIN/spike-host" --listen 127.0.0.1:4433 --codec "$codec" $HOST_FLAGS -- "${app[@]}" >/dev/null 2>&1 &
    sleep 2
    addr=127.0.0.1:4433
    if [[ $rtt != 0 ]]; then
      "$BIN/spike-netsim" --listen 127.0.0.1:4434 --rtt-ms "$rtt" --loss-pct "$LOSS" 2>/dev/null &
      addr=127.0.0.1:4434
      sleep 0.5
    fi
    for mode in $MODES; do
      flags=()
      [[ $mode == cold ]] && flags+=(--cold)
      out=$("$BIN/spike-viewer" --connect "$addr" --reattach "$COUNT" "${flags[@]}" 2>&1 | sed 's/\x1b\[[0-9;]*m//g')
      summary=$(grep -oE "reattach \(.*" <<<"$out" || echo "failed")
      first=$(grep -oE "first frame [0-9.]+ ms \([^)]*\)" <<<"$out" | tail -1)
      printf "%-5s %-4s rtt %3sms loss %s%%  %-4s | %s | last %s\n" "$WORKLOAD" "$codec" "$rtt" "$LOSS" "$mode" "${summary#reattach }" "$first"
    done
    pkill -x spike-netsim 2>/dev/null || true
    pkill -x spike-host 2>/dev/null || true
    pkill -x mpv 2>/dev/null || true
    sleep 1
  done
done
