#!/usr/bin/env bash
# Blind A/B test for the Stage 0 exit criterion: are typing and scrolling at
# 150 ms RTT judged usable, against the same app running locally?
#
# Each trial opens a window with a task under a hidden condition: copy a
# sentence in foot, scroll a long file in foot, or read, scroll and type in a
# browser (Chromium, throwaway profile, software rendering, no extensions).
# "local" runs the app natively on this desktop; anything else runs it in
# spike-host and shows it in spike-viewer through spike-netsim. Remote windows are made to match local ones: same scale,
# keyboard layout and key repeat as this Hyprland session, the same app id (so
# the same window rules apply), plain titles, a text cursor. After each trial
# the participant rates it; conditions are revealed only in the summary.
#
#   [CONDITIONS="local lan 50-1 150-1"] [TASKS="typing scrolling browser"] [REPS=2] \
#   [TRIAL_SECS=40] [CODEC=zstd] [SEED=<n>] scripts/ab-test.sh <participant>
#
# Conditions: "local", "lan" (proxy, no delay), or "<rtt_ms>[-<loss_pct>]"; a
# trailing "p" on a remote condition turns on prediction: local echo of typed
# characters and predictive scrolling (e.g. "150-1p", "lanp").
# Results: one CSV per session in ab-results/, including measured
# key-to-frame and scroll-to-frame latency for remote trials. AB_DRY=1 runs the plumbing headless
# with scripted keypresses and no prompts (for testing the harness itself).
set -euo pipefail

PARTICIPANT=${1:?usage: scripts/ab-test.sh <participant>}
CONDITIONS=${CONDITIONS:-local lan 50-1 150-1}
TASKS=${TASKS:-typing scrolling}
BROWSER=${BROWSER:-chromium}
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
# The browser task's page: a text box, then a long article to scroll.
python3 - "$WORK/page.html" <<'PY'
import sys
words = "the quick brown fox jumps over the lazy dog while five wizards box and pack jugs of liquor".split()
paras = "".join(
    f"<h2>Section {i}</h2><p>" + " ".join(words[(i * 7 + j) % len(words)] for j in range(90)).capitalize() + ".</p>"
    for i in range(1, 61))
open(sys.argv[1], "w").write(f'''<!doctype html><html><head><meta charset="utf-8"><title>Reading test</title>
<style>body{{font-family:sans-serif;max-width:46em;margin:2em auto;line-height:1.5;padding:0 1em}}
textarea{{width:100%;height:4em;font-size:1em}}</style></head><body><h1>Reading test</h1>
<p>Click the box and type the sentence from the terminal, then scroll down through the article.</p>
<textarea autofocus></textarea>{paras}</body></html>''')
PY
browser_cmd=("$BROWSER" --ozone-platform=wayland --user-data-dir="$WORK/browser-profile" --no-first-run
  --no-default-browser-check --disable-gpu --disable-extensions --disable-features=Translate "file://$WORK/page.html")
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

echo "participant,trial,task,condition,rating,usable,guess,latency_samples,latency_p50_ms,latency_p95_ms,seconds,predicted_ok,predicted_miss,scroll_ok,scroll_miss,scroll_samples,scroll_p50_ms,scroll_p95_ms,appeared_ms" >"$OUT"
cat <<INTRO

  Blind A/B: $N trials of about ${TRIAL_SECS}s, typing and scrolling in a terminal.
  Some windows are local, some are remote over a simulated network. You won't
  be told which until the end. Each trial opens a window: do the task, then
  close it (or wait; it closes itself). Then rate how it felt.

  Scale $SCALE, keyboard ${KB_LAYOUT:-us}, repeat ${REPEAT_DELAY:-?} ms / ${REPEAT_RATE:-?} per s, seed $SEED.

INTRO

# How long remote windows take to appear after Enter (ms), per task, so local
# windows can be held back the same. The host is started before the prompt
# but launches the app only when the viewer attaches, so on Enter both kinds
# of trial visibly start the app; the remote one also connects and makes a
# resize round trip. Local trials wait the remote median less the app's own
# start-up (it's part of both).
declare -A APPEARED=()
declare -A STARTUP_MS=([typing]=150 [scrolling]=150 [browser]=1200)
local_delay() { # local_delay <task>
  python3 - "${STARTUP_MS[$1]}" ${APPEARED[$1]:-} <<'PY'
import statistics, sys
startup, times = int(sys.argv[1]), [int(t) for t in sys.argv[2:]]
# Before any remote trial of this task: a guess.
print(max(0.0, (statistics.median(times) if times else startup + 450) - startup) / 1000)
PY
}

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
    browser)
      sentence=${SENTENCES[RANDOM % ${#SENTENCES[@]}]}
      app=("${browser_cmd[@]}")
      what="in the browser, click the box and type: \"$sentence\", then scroll down the article" ;;
    *) echo "unknown task $task" >&2; exit 1 ;;
  esac
  echo "  Trial $((i + 1)) of $N: $what."
  latency=""
  scrolling=""
  prediction=""
  appeared=""
  viewer_flags=(--blind-app-id foot --blind-cursor text)
  [[ $task == browser ]] && viewer_flags=(--blind-app-id "$BROWSER" --blind-cursor default)
  net=$cond
  if [[ $cond != local && $cond == *p ]]; then net=${cond%p}; viewer_flags+=(--predict); fi
  if [[ $cond != local ]]; then
    # Start the session while the participant reads: Enter only attaches.
    rtt=0 loss=0
    if [[ $net != lan ]]; then rtt=${net%%-*}; [[ $net == *-* ]] && loss=${net#*-}; fi
    "$BIN/spike-host" "${host_flags[@]}" --launch-on-attach -- "${app[@]}" >"$WORK/host.log" 2>&1 &
    PIDS+=($!)
    "$BIN/spike-netsim" --listen 127.0.0.1:4434 --rtt-ms "$rtt" --loss-pct "$loss" >/dev/null 2>&1 &
    PIDS+=($!)
    for _ in $(seq 50); do grep -q "waiting for a viewer" "$WORK/host.log" 2>/dev/null && break; sleep 0.1; done
  fi
  [[ $AB_DRY == 1 ]] || read -rp "  Press Enter to start. " _ </dev/tty
  started=$(date +%s.%N)
  if [[ $cond == local ]]; then
    [[ $AB_DRY == 1 ]] && { echo "  (dry run: skipping the local window)"; } || {
      sleep "$(local_delay "$task")" # as long as remote windows take to appear
      timeout "$TRIAL_SECS" "${app[@]}" >/dev/null 2>&1 || true
    }
  else
    if [[ $AB_DRY == 1 ]]; then
      "$BIN/spike-viewer" --connect 127.0.0.1:4434 --headless --probe 20 --probe-interval-ms 150 --stats-secs 3600 >"$WORK/viewer.log" 2>&1 || true
      latency=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/viewer.log" | grep -oE "probe: .*" | sed 's/^probe: //' || true)
    else
      "$BIN/spike-viewer" --connect 127.0.0.1:4434 --exit-after-secs "$TRIAL_SECS" "${viewer_flags[@]}" >"$WORK/viewer.log" 2>&1 || true
      latency=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/viewer.log" | grep -oE "input latency: .*" | sed 's/^input latency: //' || true)
      scrolling=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/viewer.log" | grep -oE "scroll latency: .*" | sed 's/^scroll latency: //' || true)
      appeared=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/viewer.log" | grep -oE "window presented [0-9]+ ms" | head -1 | grep -oE "[0-9]+" || true)
      [[ -n $appeared ]] && APPEARED[$task]="${APPEARED[$task]:-} $appeared"
      prediction=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/viewer.log" | grep -oE "prediction: .*" || true)
    fi
    stop_trial
  fi
  # A browser outlives its window's display going away now and then.
  [[ $task == browser ]] && { pkill -f -- "--user-data-dir=$WORK/browser-profile" 2>/dev/null || true; sleep 0.5; }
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
  count() { grep -oE "[0-9]+ $1" <<<"$prediction" | head -1 | cut -d' ' -f1 || true; }
  pred_ok=$(count "keystrokes confirmed"); pred_miss=$(count "keystrokes mispredicted")
  scroll_ok=$(count "scrolls confirmed"); scroll_miss=$(count "scrolls mispredicted")
  echo "$PARTICIPANT,$((i + 1)),$task,$cond,$rating,$usable,$guess,${samples:-},${p50:-},${p95:-},$seconds,${pred_ok:-},${pred_miss:-},${scroll_ok:-},${scroll_miss:-},$(grep -oE "^[0-9]+ samples" <<<"$scrolling" | cut -d' ' -f1 || true),$(grep -oE "p50 [0-9.]+" <<<"$scrolling" | cut -d' ' -f2 || true),$(grep -oE "p95 [0-9.]+" <<<"$scrolling" | cut -d' ' -f2 || true),${appeared:-}" >>"$OUT"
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
