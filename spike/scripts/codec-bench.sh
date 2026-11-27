#!/usr/bin/env bash
# Bandwidth and cost of each codec on scrolling text and real video, over loopback.
# Unprivileged. Run after `cargo build --release` in spike/.
#
#   scripts/codec-bench.sh [seconds=15] [h264_qp=22] [workloads="scroll video"] [codecs="zstd h264"]
#
# Per cell: delivered fps, payload and on-the-wire kbit/s, mean encode and decode
# time per frame, worst frame gaps, and host and viewer CPU (% of one core) over
# the measured window. NET="--rtt-ms 150 --loss-pct 1" routes through spike-netsim.
# SIZE=3840x2160 sizes the window (physical pixels) and SCALE=1.5 sets the
# session scale, so apps render text as on a 4K screen at 1.5x.
set -euo pipefail

SECS=${1:-15}
QP=${2:-22}
WORKLOADS=${3:-scroll video}
CODECS=${4:-zstd h264}
DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$DIR/target/release"
VIDEO=${VIDEO:-/usr/share/omarchy/themes/everforest/backgrounds/intros/1-tree-tops.mp4}
TMP=$(mktemp -d)
TICK=$(getconf CLK_TCK)

NET=${NET:-}
SIZE=${SIZE:-}
SCALE=${SCALE:-1}
viewer_size=()
[[ -n $SIZE ]] && viewer_size=(--resize "$SIZE")
stop_all() { pkill -x spike-viewer 2>/dev/null || true; pkill -x spike-netsim 2>/dev/null || true; pkill -x spike-host 2>/dev/null || true; }
cleanup() { stop_all; rm -rf "$TMP"; }
trap cleanup EXIT
stop_all
connect=127.0.0.1:4433
if [[ -n $NET ]]; then
  # shellcheck disable=SC2086 # NET is a list of flags
  "$BIN/spike-netsim" --listen 127.0.0.1:4434 --upstream 127.0.0.1:4433 $NET 2>/dev/null &
  connect=127.0.0.1:4434
fi

cpu_ticks() { awk '{print $14 + $15}' "/proc/$1/stat"; }

for workload in $WORKLOADS; do
  case $workload in
    scroll) app=(foot "$DIR/scripts/scroll-text.sh") ;;
    video) app=(mpv --vo=wlshm --no-audio --loop=inf --no-osc --no-input-default-bindings --really-quiet "$VIDEO") ;;
    *) echo "unknown workload $workload" >&2; exit 1 ;;
  esac
  for codec in $CODECS; do
    "$BIN/spike-host" --listen 127.0.0.1:4433 --codec "$codec" --h264-qp "$QP" --scale "$SCALE" -- "${app[@]}" >"$TMP/host.log" 2>&1 &
    host=$!
    sleep 2
    "$BIN/spike-viewer" --connect "$connect" --headless --stats-secs 5 "${viewer_size[@]}" >"$TMP/viewer.log" 2>&1 &
    viewer=$!
    sleep 6 # skip the first stats interval (startup and keyframe)
    h0=$(cpu_ticks $host); v0=$(cpu_ticks $viewer)
    sleep "$SECS"
    h1=$(cpu_ticks $host); v1=$(cpu_ticks $viewer)
    kill $viewer; wait $viewer 2>/dev/null || true
    kill $host; wait $host 2>/dev/null || true
    sleep 1
    sed 's/\x1b\[[0-9;]*m//g' "$TMP/viewer.log" | grep " fps " | tail -n +2 | awk -v h=$((h1 - h0)) -v v=$((v1 - v0)) \
      -v t="$TICK" -v s="$SECS" -v w="$workload" -v c="$codec" -v q="$QP" '
      { fps += $4; pay += $11; wire += $14; enc += $21; dec += $25; gap = ($31 > gap) ? $31 : gap; gmax = ($34 > gmax) ? $34 : gmax; n++ }
      END {
        label = (c == "h264") ? c " qp" q : c
        if (n == 0) { printf "%-7s %-11s no stats\n", w, label; exit }
        printf "%-7s %-11s %5.1f fps  %7.0f kbit/s payload  %7.0f on wire  enc %5.2f ms  dec %5.2f ms  gap p99 %4.0f max %4.0f ms  host cpu %3.0f%%  viewer cpu %3.0f%%\n",
          w, label, fps/n, pay/n, wire/n, enc/n, dec/n, gap, gmax, 100*h/t/s, 100*v/t/s }'
  done
done
