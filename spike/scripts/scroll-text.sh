#!/usr/bin/env bash
# Scrolling terminal workload: about 60 varied lines a second, like a busy log.
words=(alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa)
i=0
while :; do
  line=$(printf '%06d' $((i++)))
  for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do line+=" ${words[RANDOM % 16]}"; done
  printf '%s %s\n' "$line" "$RANDOM$RANDOM"
  sleep 0.016
done
