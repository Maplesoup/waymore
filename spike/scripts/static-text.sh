#!/usr/bin/env bash
# Idle terminal workload: a screenful of syntax-highlighted code, then nothing.
bat --color=always --style=numbers --paging=never --theme=ansi "$(dirname "$0")/../host/src/net.rs" | head -n "$(($(tput lines) - 1))"
exec sleep infinity
