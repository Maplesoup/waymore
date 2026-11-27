#!/usr/bin/env bash
# Typing latency while a window scrolls continuously, over a delayed, lossy or
# rate-limited link. Unprivileged (spike-netsim).
#
#   [RATE=kbps] [BURST=packets] [CCS="bbr"] [BPS="on"] [FECS="off on"] [WORKLOAD=scroll|video] [WARMUP=secs] \
#     scripts/scroll-latency.sh [rtt_ms=150] [loss_pct=1] [codec=h264] [presses=60]
#
# CCS: congestion controllers, BPS: frame backpressure off/on, FECS: datagram
# path off (every frame and input on the reliable stream) or on (FEC-coded
# frame datagrams with NACK resends, duplicated input datagrams).
#
# The workload keeps the link busy; the probe measures how long input takes to
# show up behind it. Stats are means over the run (fps, kbit/s on the wire),
# the worst 5-second interval (frame gaps), and totals (FEC-repaired frames,
# frames resent on the stream, NACKs).
set -euo pipefail

RTT=${1:-150}
LOSS=${2:-1}
CODEC=${3:-h264}
PRESSES=${4:-60}
RATE=${RATE:-0}
BURST=${BURST:-1}
CCS=${CCS:-bbr}
BPS=${BPS:-on}
FECS=${FECS:-off on}
WORKLOAD=${WORKLOAD:-scroll}
WARMUP=${WARMUP:-0}
DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$DIR/target/release"
VIDEO=${VIDEO:-/usr/share/omarchy/themes/matte-black/backgrounds/intros/0-ship-at-sea.mp4}

case $WORKLOAD in
  scroll) app=(foot "$DIR/scripts/scroll-text.sh") ;;
  video) app=(mpv --vo=wlshm --no-audio --loop=inf --no-osc --really-quiet "$VIDEO") ;;
  *) echo "unknown workload $WORKLOAD" >&2; exit 1 ;;
esac

stop_all() { pkill -x spike-viewer 2>/dev/null || true; pkill -x spike-netsim 2>/dev/null || true; pkill -x spike-host 2>/dev/null || true; }
trap stop_all EXIT
stop_all

for cc in $CCS; do
  for bp in $BPS; do
    for fec in $FECS; do
      host_flags=(--congestion "$cc")
      viewer_flags=(--congestion "$cc")
      [[ $bp == off ]] && host_flags+=(--no-backpressure)
      [[ $fec == off ]] && host_flags+=(--no-fast-path) && viewer_flags+=(--no-fast-path)
      "$BIN/spike-host" --listen 127.0.0.1:4433 --codec "$CODEC" "${host_flags[@]}" -- "${app[@]}" >/dev/null 2>&1 &
      sleep 2
      "$BIN/spike-netsim" --listen 127.0.0.1:4434 --rtt-ms "$RTT" --loss-pct "$LOSS" --burst-len "$BURST" --rate-kbps "$RATE" 2>/dev/null &
      sleep 0.5
      out=$("$BIN/spike-viewer" --connect 127.0.0.1:4434 --headless --probe "$PRESSES" --probe-interval-ms 250 --probe-warmup-secs "$WARMUP" \
        --stats-secs 5 "${viewer_flags[@]}" 2>&1 | sed 's/\x1b\[[0-9;]*m//g')
      stats=$(grep " fps " <<<"$out" | sed 's/.*| rtt [^|]*| //; s/ FEC-repaired, / /; s/ via stream, / /; s/ NACKs//' | paste - <(grep " fps " <<<"$out") | awk '
        { rep += $1; str += $2; nk += $3; fps += $7; kb += $17; gap = ($34 > gap) ? $34 : gap; gmax = ($37 > gmax) ? $37 : gmax; n++ }
        END { if (n) printf "%5.1f fps %6.0f kbit/s  gap p99 %4.0f max %5.0f ms  repaired %4d resent %3d nacks %3d", fps/n, kb/n, gap, gmax, rep, str, nk }')
      probe=$(grep -oE "probe: [0-9]+ samples.*" <<<"$out" || echo "probe: failed")
      printf "%-6s %-4s rtt %sms loss %s%% burst %s rate %s  %-5s bp %-3s fec %-3s | %s | %s\n" \
        "$WORKLOAD" "$CODEC" "$RTT" "$LOSS" "$BURST" "$RATE" "$cc" "$bp" "$fec" "$stats" "${probe#probe: }"
      stop_all
      sleep 1
    done
  done
done
