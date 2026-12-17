#!/bin/sh
# A Windows 11 VM for the Windows viewer (docs/plan.md, Stage 4), in KVM
# through dockur/windows (QEMU in a container; needs /dev/kvm and Docker or
# Podman). Windows 11 Enterprise with Microsoft's evaluation key: good for
# 90 days, then `reset` and `start` install it afresh.
#
#   scripts/windows-vm.sh start    first run downloads and installs Windows (~30 min)
#   scripts/windows-vm.sh tools    installs (or updates) MSVC's Build Tools and Rust in it
#   scripts/windows-vm.sh ssh [cmd]  a shell (PowerShell) in it, or a command
#   scripts/windows-vm.sh sync     copies the working tree to C:\src\waymore
#                                  (tracked and untracked files; its target\ kept)
#   scripts/windows-vm.sh cargo ARGS  cargo there, in C:\src\waymore (MSVC; the
#                                  Build Tools' CMake on PATH for C dependencies)
#   scripts/windows-vm.sh portable sync, then CI's Windows checks there: clippy and
#                                  the tests of .github/ci/portable.sh's crates
#   scripts/windows-vm.sh stop     shuts Windows down
#   scripts/windows-vm.sh reset    stops it and deletes its disk
#
# Its disk, password and SSH key are in $WAYMORE_VM_DIR (default
# ~/vms/win11). It listens only on this machine: its console at
# http://127.0.0.1:8006, SSH on 127.0.0.1:2222. No audio device.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
dir=${WAYMORE_VM_DIR:-$HOME/vms/win11}
name=waymore-win11
# Pinned: the image as first tried (2026-12-16).
image=docker.io/dockurr/windows@sha256:16fd7c39a3e48bb946d29c59dc6015942e5b900a1fa5d7e5552053bfc48ee2ea
engine=$(command -v docker || command -v podman)
key="$dir/ssh/id_ed25519"

ssh_to() {
  ssh -i "$key" -p 2222 -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$dir/ssh/known_hosts" \
    -o ConnectTimeout=5 -o LogLevel=ERROR "waymore@127.0.0.1" "$@"
}

case "${1:-}" in
start)
  mkdir -p "$dir/storage" "$dir/ssh" "$dir/oem" "$dir/shared"
  # On btrfs, no copy-on-write for the disk (files made after this inherit it).
  chattr +C "$dir/storage" 2>/dev/null || true
  [ -f "$key" ] || ssh-keygen -q -t ed25519 -N "" -C "waymore-win11" -f "$key"
  [ -f "$dir/password" ] || (umask 077; head -c 18 /dev/urandom | base64 | tr -d '/+=' >"$dir/password")
  cp "$root"/testkit/vm/windows/oem/* "$dir/oem/"
  cp "$key.pub" "$dir/oem/authorized_keys"
  if "$engine" container inspect "$name" >/dev/null 2>&1; then
    "$engine" start "$name" >/dev/null
  else
    "$engine" run -d --name "$name" \
      -e VERSION=11e -e RAM_SIZE=8G -e CPU_CORES=6 -e DISK_SIZE=96G \
      -e USERNAME=waymore -e PASSWORD="$(cat "$dir/password")" -e LOG=Y -e AUDIO=N \
      -p 127.0.0.1:8006:8006 -p 127.0.0.1:2222:22 \
      --device=/dev/kvm --device=/dev/net/tun --cap-add NET_ADMIN \
      -v "$dir/storage:/storage" -v "$dir/oem:/oem" -v "$dir/shared:/shared" \
      --stop-timeout 120 "$image" >/dev/null
  fi
  echo "windows-vm: started; console http://127.0.0.1:8006, then: $0 ssh"
  ;;
tools)
  # Written there, then run whole (-Command - runs stdin a line at a time).
  ssh_to '[IO.File]::WriteAllText("$env:TEMP\tools.ps1", [Console]::In.ReadToEnd()); powershell -NoProfile -ExecutionPolicy Bypass -File "$env:TEMP\tools.ps1"; exit $LASTEXITCODE' \
    <"$root/testkit/vm/windows/tools.ps1"
  ;;
ssh)
  shift
  ssh_to "$@"
  ;;
sync)
  # Replaced whole but for target\, so files deleted here go there too.
  (cd "$root" && git ls-files -z -co --exclude-standard | tar --null --ignore-failed-read -T - -czf - 2>/dev/null) |
    ssh_to 'New-Item -ItemType Directory -Force C:\src\waymore | Out-Null; Get-ChildItem C:\src\waymore -Exclude target | Remove-Item -Recurse -Force; cmd /c "tar -xzf - -C C:\src\waymore"'
  ;;
cargo)
  shift
  # CMake 4 configures the Opus audiopus_sys bundles only with this.
  ssh_to "\$env:PATH = \"\$env:USERPROFILE\\.cargo\\bin;\$(Resolve-Path 'C:\\Program Files (x86)\\Microsoft Visual Studio\\*\\BuildTools\\Common7\\IDE\\CommonExtensions\\Microsoft\\CMake\\CMake\\bin');\$env:PATH\"; \$env:CMAKE_POLICY_VERSION_MINIMUM = '3.5'; cd C:\\src\\waymore; cmd /c \"cargo $* 2>&1\"; exit \$LASTEXITCODE"
  ;;
portable)
  "$0" sync
  crates=$(sed -n '/^crates="/,/"$/p' "$root/.github/ci/portable.sh" | tr -d '"' | sed 's/^crates=//' | tr -s ' \n' ' ')
  args=""
  for c in $crates; do args="$args -p $c"; done
  "$0" cargo clippy --locked --all-targets $args -- -D warnings
  "$0" cargo test --locked $args
  ;;
stop)
  "$engine" stop -t 120 "$name" >/dev/null
  ;;
reset)
  "$engine" rm -f "$name" >/dev/null 2>&1 || true
  rm -rf -- "$dir/storage"
  ;;
*)
  sed -n '2,/^set -eu/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
  exit 2
  ;;
esac
