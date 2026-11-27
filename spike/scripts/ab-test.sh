#!/usr/bin/env bash
# Blind A/B test for the Stage 0 exit criterion: are typing and scrolling at
# 150 ms RTT judged usable, against the same app running locally?
#
# Each trial opens a foot window with a task (copy a sentence, or scroll a long
# file) under a hidden condition: "local" runs foot natively on this desktop;
# anything else runs it in spike-host and shows it in spike-viewer through
# spike-netsim. Remote windows are made to match local ones: same scale,
# keyboard layout and key repeat as this Hyprland session, the same app id (so
# the same window rules apply), plain titles, a text cursor. After each trial
# the participant rates it; conditions are revealed only in the summary.
#
#   [CONDITIONS="local lan 50-1 150-1"] [TASKS="typing scrolling"] [REPS=2] \
#   [TRIAL_SECS=40] [CODEC=zstd] [SEED=<n>] scripts/ab-test.sh <participant>
#
# Conditions: "local", "lan" (proxy, no delay), or "<rtt_ms>[-<loss_pct>]"; a
# trailing "p" on a remote condition turns on predictive local echo (e.g.
# "150-1p", "lanp").
# Results: one CSV per session in ab-results/, including measured
# key-to-frame latency for remote trials. AB_DRY=1 runs the plumbing headless
# with scripted keypresses and no prompts (for testing the harness itself).
set -euo pipefail

PARTICIPANT=${1:?usage: scripts/ab-test.sh <participant>}
CONDITIONS=${CONDITIONS:-local lan 50-1 150-1}
TASKS=${TASKS:-typing scrolling}
REPS=${REPS:-2}
TRIAL_SECS=${TRIAL_SECS:-40}
CODEC=${CODEC:-zstd}
SEED=${SEED:-$RANDOM}
AB_DRY=${AB_DRY:-0}
DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$DIR/target/release"
RESULTS_DIR=${RESULTS_DIR:-$DIR/ab-results}
WORK="${XDG_RUNTIME_DIR:-/tmp}/pw-ab"
mkdir -p "$RESULTS_DIR" "$WORK"
OUT="$RESULTS_DIR/$(date +%Y%m%d-%H%M%S)-$PARTICIPANT.csv"

# This desktop's settings, so remote windows can't be told apart by them.
hypr_opt() { hyprctl -j getoption "$1" 2>/dev/null | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("int", d.get("str", "")))' 2>/dev/null || true; }
SCALE=${SCALE:-$(hyprctl -j monitors 2>/dev/null | python3 -c 'import json,sys; m=json.load(sys.stdin); f=[x for x in m if x.get("focused")] or m; print(f[0]["scale"])' 2>/dev/null || echo 1)}
KB_LAYOUT=$(hypr_opt input:kb_layout); KB_VARIANT=$(hypr_opt input:kb_variant); KB_OPTIONS=$(hypr_opt input:kb_options)
REPEAT_RATE=$(hypr_opt input:repeat_rate); REPEAT_DELAY=$(hypr_opt input:repeat_delay)
host_flags=(--listen 127.0.0.1:4433 --codec "$CODEC" --scale "$SCALE" --kb-layout "${KB_LAYOUT:-us}" --kb-variant "${KB_VARIANT:-}"
  --repeat-rate "${REPEAT_RATE:-25}" --repeat-delay "${REPEAT_DELAY:-200}")
[[ -n ${KB_OPTIONS:-} ]] && host_flags+=(--kb-options "$KB_OPTIONS")

PIDS=()
stop_trial() {
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  for pid in "${PIDS[@]}"; do wait "$pid" 2>/dev/null || true; done
  PIDS=()
}
trap stop_trial EXIT

# The scrolling task's file: a few thousand lines of highlighted code.
bat --color=always --style=numbers --paging=never --theme=ansi "$DIR"/host/src/*.rs "$DIR"/proto/src/*.rs \
  "$DIR"/viewer/src/*.rs "$DIR"/video/src/*.rs >"$WORK/scroll.txt"
SENTENCES=(
  "The quick brown fox jumps over the lazy dog."
  "Pack my box with five dozen liquor jugs."
  "How vexingly quick daft zebras jump!"
  "Sphinx of black quartz, judge my vow."
  "The five boxing wizards jump quickly."
  "Jackdaws love my big sphinx of quartz."
)

# Every task x condition x rep, in a seeded random order.
mapfile -t TRIALS < <(python3 - "$SEED" "$REPS" "$TASKS" "$CONDITIONS" <<'PY'
import random, sys
seed, reps, tasks, conds = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3].split(), sys.argv[4].split()
trials = [f"{t} {c}" for t in tasks for c in conds for _ in range(reps)]
random.Random(seed).shuffle(trials)
print("\n".join(trials))
PY
)
N=${#TRIALS[@]}

echo "participant,trial,task,condition,rating,usable,guess,latency_samples,latency_p50_ms,latency_p95_ms,seconds,predicted_ok,predicted_miss" >"$OUT"
cat <<INTRO

  Blind A/B: $N trials of about ${TRIAL_SECS}s, typing and scrolling in a terminal.
  Some windows are local, some are remote over a simulated network. You won't
  be told which until the end. Each trial opens a window: do the task, then
  close it (or wait; it closes itself). Then rate how it felt.

  Scale $SCALE, keyboard ${KB_LAYOUT:-us}, repeat ${REPEAT_DELAY:-?} ms / ${REPEAT_RATE:-?} per s, seed $SEED.

INTRO

ask() { # ask <prompt> <regex> -> REPLY
  while :; do
    read -rp "  $1" REPLY </dev/tty
    [[ $REPLY =~ $2 ]] && return
  done
}

for i in "${!TRIALS[@]}"; do
  read -r task cond <<<"${TRIALS[$i]}"
  case $task in
    typing)
      sentence=${SENTENCES[RANDOM % ${#SENTENCES[@]}]}
      app=(foot "$DIR/scripts/ab-typing.sh" "$sentence")
      what="type the sentence shown in the window" ;;
    scrolling)
      app=(foot less -R "$WORK/scroll.txt")
      what="scroll up and down the file (mouse wheel, arrows, PageUp/PageDown, g/G)" ;;
    *) echo "unknown task $task" >&2; exit 1 ;;
  esac
  echo "  Trial $((i + 1)) of $N: $what."
  [[ $AB_DRY == 1 ]] || read -rp "  Press Enter to start. " _ </dev/tty
  started=$(date +%s.%N)
  latency=""
  prediction=""
  viewer_flags=()
  net=$cond
  if [[ $cond != local && $cond == *p ]]; then net=${cond%p}; viewer_flags+=(--predict); fi
  if [[ $cond == local ]]; then
    [[ $AB_DRY == 1 ]] && { echo "  (dry run: skipping the local window)"; } || {
      sleep 2 # remote trials take about this long to appear
      timeout "$TRIAL_SECS" "${app[@]}" >/dev/null 2>&1 || true
    }
  else
    rtt=0 loss=0
    if [[ $net != lan ]]; then rtt=${net%%-*}; [[ $net == *-* ]] && loss=${net#*-}; fi
    "$BIN/spike-host" "${host_flags[@]}" -- "${app[@]}" >"$WORK/host.log" 2>&1 &
    PIDS+=($!)
    "$BIN/spike-netsim" --listen 127.0.0.1:4434 --rtt-ms "$rtt" --loss-pct "$loss" >/dev/null 2>&1 &
    PIDS+=($!)
    for _ in $(seq 50); do grep -q "waiting for a viewer" "$WORK/host.log" 2>/dev/null && break; sleep 0.1; done
    sleep 1 # let the app start inside the host
    if [[ $AB_DRY == 1 ]]; then
      "$BIN/spike-viewer" --connect 127.0.0.1:4434 --headless --probe 20 --probe-interval-ms 150 --stats-secs 3600 >"$WORK/viewer.log" 2>&1 || true
      latency=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/viewer.log" | grep -oE "probe: .*" | sed 's/^probe: //' || true)
    else
      "$BIN/spike-viewer" --connect 127.0.0.1:4434 --blind-app-id foot --exit-after-secs "$TRIAL_SECS" "${viewer_flags[@]}" >"$WORK/viewer.log" 2>&1 || true
      latency=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/viewer.log" | grep -oE "input latency: .*" | sed 's/^input latency: //' || true)
      prediction=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/viewer.log" | grep -oE "prediction: .*" || true)
    fi
    stop_trial
  fi
  seconds=$(python3 -c "import sys; print(round($(date +%s.%N) - $started, 1))")
  samples=$(grep -oE "^[0-9]+ samples" <<<"$latency" | cut -d' ' -f1 || true)
  p50=$(grep -oE "p50 [0-9.]+" <<<"$latency" | cut -d' ' -f2 || true)
  p95=$(grep -oE "p95 [0-9.]+" <<<"$latency" | cut -d' ' -f2 || true)
  if [[ $AB_DRY == 1 ]]; then
    rating=0 usable=- guess=-
  else
    ask "How responsive did that feel? 1 unusable, 2 poor, 3 usable, 4 good, 5 like local: " '^[1-5]$'; rating=$REPLY
    ask "Could you work like this all day? [y/n]: " '^[yn]$'; usable=$REPLY
    ask "Was it local or remote? [l/r]: " '^[lr]$'; guess=$REPLY
  fi
  pred_ok=$(grep -oE "[0-9]+ keystrokes confirmed" <<<"$prediction" | cut -d' ' -f1 || true)
  pred_miss=$(grep -oE "[0-9]+ mispredicted" <<<"$prediction" | cut -d' ' -f1 || true)
  echo "$PARTICIPANT,$((i + 1)),$task,$cond,$rating,$usable,$guess,${samples:-},${p50:-},${p95:-},$seconds,${pred_ok:-},${pred_miss:-}" >>"$OUT"
  echo
done

echo "  Done. Results: $OUT"
python3 - "$OUT" <<'PY'
import csv, statistics, sys
rows = list(csv.DictReader(open(sys.argv[1])))
order = []
for r in rows:
    if (r["task"], r["condition"]) not in order:
        order.append((r["task"], r["condition"]))
print(f"\n  {'task':<10} {'condition':<10} {'n':>2} {'rating':>6} {'usable':>6} {'said local':>10} {'latency p50':>11} {'p95':>6}")
for task, cond in sorted(order):
    g = [r for r in rows if r["task"] == task and r["condition"] == cond]
    num = lambda k: [float(r[k]) for r in g if r[k] not in ("", "-")]
    mean = lambda v: f"{statistics.mean(v):.1f}" if v else "-"
    med = lambda v: f"{statistics.median(v):.0f}" if v else "-"
    pct = lambda k, yes: f"{100 * sum(r[k] == yes for r in g) / len(g):.0f}%" if all(r[k] != "-" for r in g) else "-"
    print(f"  {task:<10} {cond:<10} {len(g):>2} {mean(num('rating')):>6} {pct('usable', 'y'):>6} {pct('guess', 'l'):>10} {med(num('latency_p50_ms')):>8} ms {med(num('latency_p95_ms')):>6}")
slow = [r for r in rows if r["condition"].startswith("150")]
if slow and all(r["usable"] != "-" for r in slow):
    verdict = "yes" if all(r["usable"] == "y" for r in slow) else "no"
    print(f"\n  Exit criterion (every 150 ms trial usable): {verdict}")
PY
