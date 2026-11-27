#!/usr/bin/env bash
# A/B typing task: shows a sentence to copy, then echoes whatever is typed.
clear
printf '\n  Type this sentence, then close the window (or keep going until time is up):\n\n  \e[1m%s\e[0m\n\n  ' "$1"
exec cat >/dev/null
