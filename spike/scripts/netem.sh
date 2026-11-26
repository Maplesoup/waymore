#!/usr/bin/env bash
# Kernel-level network emulation for the spike (needs root). For a quick,
# unprivileged alternative use spike-netsim instead.
#
#   sudo spike/scripts/netem.sh up 150 1 [rate_mbit]   # +150 ms RTT, 1% loss each way
#   sudo spike/scripts/netem.sh down
#
# Creates network namespace "pwspike" joined to the host by a veth pair:
#   host side   10.77.0.1  (run spike-host --listen 10.77.0.1:4433)
#   viewer side 10.77.0.2  (run the viewer inside the namespace)
# Delay is split evenly between the two directions.
set -euo pipefail

NS=pwspike
HOST_IF=pw-host
VIEW_IF=pw-view
PORT=4433 # matches spike_proto::DEFAULT_PORT
# One definition, so `down` deletes exactly the rule `up` added.
UFW_RULE=(in on "$HOST_IF" to any port "$PORT" proto udp)

case "${1:-}" in
  up)
    rtt=${2:?usage: up <rtt_ms> [loss_pct] [rate_mbit]}
    loss=${3:-0}
    rate=${4:-}
    half=$((rtt / 2))
    opts="delay ${half}ms loss ${loss}%"
    [[ -n "$rate" ]] && opts="$opts rate ${rate}mbit"

    ip netns add "$NS"
    ip link add "$HOST_IF" type veth peer name "$VIEW_IF"
    ip link set "$VIEW_IF" netns "$NS"
    ip addr add 10.77.0.1/24 dev "$HOST_IF"
    ip link set "$HOST_IF" up
    ip -n "$NS" addr add 10.77.0.2/24 dev "$VIEW_IF"
    ip -n "$NS" link set "$VIEW_IF" up
    ip -n "$NS" link set lo up
    # shellcheck disable=SC2086
    tc qdisc add dev "$HOST_IF" root netem $opts
    # shellcheck disable=SC2086
    ip netns exec "$NS" tc qdisc add dev "$VIEW_IF" root netem $opts
    # ufw's default-deny drops the namespace's traffic: open only the spike port on the veth.
    if command -v ufw >/dev/null && ufw status | grep -q "Status: active"; then
      ufw allow "${UFW_RULE[@]}" >/dev/null
      echo "ufw: allowed udp/$PORT in on $HOST_IF"
    fi

    user=${SUDO_USER:-$USER}
    uid=$(id -u "$user")
    cat <<MSG
netem up: ${opts} per direction.
1) spike-host --listen 10.77.0.1:$PORT -- foot
2) sudo ip netns exec $NS sudo -u $user env XDG_RUNTIME_DIR=/run/user/$uid \\
     spike-viewer --connect 10.77.0.1:$PORT --headless --probe 100
MSG
    ;;
  down)
    ufw delete allow "${UFW_RULE[@]}" >/dev/null 2>&1 || true
    # Deleting the namespace also destroys the veth pair.
    ip netns del "$NS" 2>/dev/null || true
    echo "netem down"
    ;;
  *)
    echo "usage: $0 up <rtt_ms> [loss_pct] [rate_mbit] | down" >&2
    exit 2
    ;;
esac
