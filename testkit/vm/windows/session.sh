#!/bin/sh
# Runs in the session container (scripts/windows-vm.sh session): a host on
# the VM's gateway address, which only the VM reaches, admitting any device
# (nothing else can reach it), with the codec asked for (PW_CODEC), and
# the apps named, from /pw (this workspace's target/debug); the notify
# example may notify. Its state is the container's own.
set -eu
export XDG_RUNTIME_DIR=/home/session/run XDG_CONFIG_HOME=/home/session/.config XDG_STATE_HOME=/home/session/.local/state
mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
/pw/pw-host --listen 172.30.0.1:4434 --codec "${PW_CODEC:-auto}" --grant org.post-wayland.Notify=notify --web-page off --prompt off --devices off >/home/session/host.log 2>&1 &
host=$!
while [ ! -S "$XDG_RUNTIME_DIR/post-wayland/host.sock" ]; do
  kill -0 $host 2>/dev/null || { echo "the host stopped" >>/home/session/host.log; exit 1; }
  sleep 0.2
done
export POST_WAYLAND_SOCKET="$XDG_RUNTIME_DIR/post-wayland/host.sock"
for app in "$@"; do
  /pw/$app >"/home/session/$(basename "$app").log" 2>&1 &
done
wait
