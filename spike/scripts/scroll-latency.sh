#!/usr/bin/env bash
# Typing latency while a window scrolls continuously, over a delayed and lossy
# link: congestion controller x frame backpressure. Unprivileged (spike-netsim).
#
#   [RATE=kbps] [CCS="cubic bbr"] scripts/scroll-latency.sh [rtt_ms=150] [loss_pct=1] [codec=h264] [presses=60]
#
# The scroll keeps the link busy; the probe measures how long input takes to
# show up behind it. Stats are the mean over the run (fps, kbit/s) and the
# worst 5-second interval (frame gaps).
set -euo pipefail

RTT=${1:-150}
LOSS=${2:-1}
CODEC=${3:-h264}
PRESSES=${4:-60}
RATE=${RATE:-0}
CCS=${CCS:-cubic bbr}
DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$DIR/target/release"

stop_all() { pkill -x spike-viewer 2>/dev/null || true; pkill -x spike-netsim 2>/dev/null || true; pkill -x spike-host 2>/dev/null || true; }
trap stop_all EXIT
stop_all

for cc in $CCS; do
  for bp in off on; do
    flags=(--congestion "$cc")
    [[ $bp == off ]] && flags+=(--no-backpressure)
    "$BIN/spike-host" --listen 127.0.0.1:4433 --codec "$CODEC" "${flags[@]}" -- foot "$DIR/scripts/scroll-text.sh" >/dev/null 2>&1 &
    sleep 2
    "$BIN/spike-netsim" --listen 127.0.0.1:4434 --rtt-ms "$RTT" --loss-pct "$LOSS" --rate-kbps "$RATE" 2>/dev/null &
    sleep 0.5
    out=$("$BIN/spike-viewer" --connect 127.0.0.1:4434 --headless --probe "$PRESSES" --probe-interval-ms 250 \
      --stats-secs 5 --congestion "$cc" 2>&1 | sed 's/\x1b\[[0-9;]*m//g')
    stats=$(grep " fps " <<<"$out" | awk '{ fps += $4; kb += $11; gap = ($31 > gap) ? $31 : gap; gmax = ($34 > gmax) ? $34 : gmax; n++ }
      END { if (n) printf "%5.1f fps %6.0f kbit/s  gap p99 %4.0f max %5.0f ms", fps/n, kb/n, gap, gmax }')
    probe=$(grep -oE "probe: [0-9]+ samples.*" <<<"$out" || echo "probe: failed")
    printf "%-4s rtt %sms loss %s%% rate %s  %-5s backpressure %-3s | %s | %s\n" "$CODEC" "$RTT" "$LOSS" "$RATE" "$cc" "$bp" "$stats" "${probe#probe: }"
    stop_all
    sleep 1
  done
done
