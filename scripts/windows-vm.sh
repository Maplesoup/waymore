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
#   scripts/windows-vm.sh desktop CMD  runs CMD on the signed-in desktop (an SSH
#                                  session has none), its output in C:\src\desktop.log
#   scripts/windows-vm.sh undesktop  ends what desktop started
#   scripts/windows-vm.sh input STEP...  mouse and keys on its desktop, by SendInput
#                                  (testkit/vm/windows/input.ps1: "move X Y", "down",
#                                  "up", "right" (a right click), "key VK", "text STRING",
#                                  "sleep MS", "copy STRING",
#                                  "paste FILE")
#   scripts/windows-vm.sh keys [TABLE [WINDOW]]  a keys table (testkit/vm/windows/
#                                  keys*.txt: US, German, French, and keys-grab.txt, keys
#                                  Windows keeps) typed at the
#                                  keys example (in the session) by scan code, and what it
#                                  got checked
#   scripts/windows-vm.sh uia WINDOW [MS]  what a screen reader sees of the window named
#                                  WINDOW, through UI Automation: its tree, and the
#                                  live-region changes (announcements) heard in MS ms
#   scripts/windows-vm.sh icon WINDOW  the small and big icons (WM_GETICON) of the window
#                                  whose title has WINDOW: sizes and centre pixels
#   scripts/windows-vm.sh clip STEP  Windows' clipboard on its desktop (testkit/vm/windows/
#                                  clip.ps1): "text T", "html", "bitmap", "png" or
#                                  "files" (as Explorer copies them) set it,
#                                  "dump" prints its formats, text, HTML and images' pixels,
#                                  and pastes files (with sizes and SHA-256s)
#   scripts/windows-vm.sh drag [log]  a Windows program's drags on its desktop
#                                  (testkit/vm/windows/drag.ps1: a window at (900, 100)
#                                  dragging text and HTML, or a file, and taking drops),
#                                  started; "log": what it has seen
#   scripts/windows-vm.sh shot FILE.png  the VM's screen, as QEMU shows it
#   scripts/windows-vm.sh session [--codec auto|zstd|h264] [APP...]  a session for its
#                                  viewer: a host and the apps (paths under target/debug,
#                                  e.g. examples/paint; "examples/clipboard @files" copies
#                                  two files made there) in a container on the VM's network,
#                                  at 172.30.0.1:4434, which only the VM reaches; the GPU's
#                                  render node for lossy windows; logs: session-log NAME
#                                  (host, paint...)
#   scripts/windows-vm.sh unsession  ends it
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
desktop)
  shift
  # A task run at once in the interactive session (/it), as the VM's user:
  # the command in a batch file (quotes don't survive PowerShell to schtasks).
  printf '@%s > C:\\src\\desktop.log 2>&1\r\n' "$*" |
    ssh_to '[IO.File]::WriteAllText("C:\src\desktop.cmd", [Console]::In.ReadToEnd()); schtasks /create /f /tn waymore-desktop /sc once /st 23:59 /it /ru waymore /tr C:\src\desktop.cmd | Out-Null; schtasks /run /tn waymore-desktop'
  ;;
input)
  shift
  # The script and its steps in files, then run hidden on the desktop, waited for.
  ssh_to '[IO.File]::WriteAllText("C:\src\input.ps1", [Console]::In.ReadToEnd())' <"$root/testkit/vm/windows/input.ps1"
  printf '%s\r\n' "$@" | ssh_to '[Console]::InputEncoding = [Text.Encoding]::UTF8; [IO.File]::WriteAllText("C:\src\input-steps.txt", [Console]::In.ReadToEnd())'
  ssh_to 'schtasks /create /f /tn waymore-input /sc once /st 23:59 /it /ru waymore /tr "powershell -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File C:\src\input.ps1" | Out-Null; schtasks /run /tn waymore-input | Out-Null; do { Start-Sleep -Milliseconds 300 } while ((schtasks /query /tn waymore-input /fo csv | ConvertFrom-Csv).Status -eq "Running")'
  ;;
undesktop)
  # Ending the task leaves what its batch file started: those are stopped
  # too (anything running from the VM's build tree).
  ssh_to 'schtasks /end /tn waymore-desktop | Out-Null; Get-Process | Where-Object { $_.Path -like "C:\src\waymore\target\*" } | Stop-Process -Force'
  ;;
keys)
  # The keys table (testkit/vm/windows/keys.txt) typed at the keys example's
  # window, as a keyboard's scan codes, and what it got checked against it.
  table=${2:-$root/testkit/vm/windows/keys.txt}
  window=${3:-Keys}
  before=$("$engine" exec "$name-session" cat /home/session/keys.log | wc -l)
  steps=$(python3 -I "$root/testkit/vm/windows/keys.py" steps "$table")
  set -f
  old_ifs=$IFS; IFS='
'
  # shellcheck disable=SC2086
  "$0" input "focus $window" "sleep 300" "layout 00000409" "sleep 300" $steps "sleep 500" "layout 00000409"
  IFS=$old_ifs; set +f
  "$engine" exec "$name-session" cat /home/session/keys.log | tail -n +$((before + 1)) |
    python3 -I "$root/testkit/vm/windows/keys.py" check "$table"
  ;;
icon)
  win=${2:?the window, by its title}
  # As uia: on the desktop (windows of other sessions aren't seen).
  ssh_to '[IO.File]::WriteAllText("C:\src\icon.ps1", [Console]::In.ReadToEnd())' <"$root/testkit/vm/windows/icon.ps1"
  printf '%s\r\n' "$win" | ssh_to '[Console]::InputEncoding = [Text.Encoding]::UTF8; [IO.File]::WriteAllText("C:\src\icon-args.txt", [Console]::In.ReadToEnd())'
  ssh_to 'Remove-Item -ErrorAction SilentlyContinue C:\src\icon.txt; schtasks /create /f /tn waymore-icon /sc once /st 23:59 /it /ru waymore /tr "powershell -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File C:\src\icon.ps1" | Out-Null; schtasks /run /tn waymore-icon | Out-Null; do { Start-Sleep -Milliseconds 300 } while ((schtasks /query /tn waymore-icon /fo csv | ConvertFrom-Csv).Status -eq "Running"); Get-Content C:\src\icon.txt'
  ;;
uia)
  win=${2:?the window to read, by name}
  # As input: the script and its arguments in files, run on the desktop
  # (UI Automation sees only its own desktop), waited for; then its answer.
  ssh_to '[IO.File]::WriteAllText("C:\src\uia.ps1", [Console]::In.ReadToEnd())' <"$root/testkit/vm/windows/uia.ps1"
  printf '%s\r\n%s\r\n' "$win" "${3:-0}" | ssh_to '[Console]::InputEncoding = [Text.Encoding]::UTF8; [IO.File]::WriteAllText("C:\src\uia-args.txt", [Console]::In.ReadToEnd())'
  ssh_to 'Remove-Item -ErrorAction SilentlyContinue C:\src\uia.txt; schtasks /create /f /tn waymore-uia /sc once /st 23:59 /it /ru waymore /tr "powershell -MTA -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File C:\src\uia.ps1" | Out-Null; schtasks /run /tn waymore-uia | Out-Null; do { Start-Sleep -Milliseconds 300 } while ((schtasks /query /tn waymore-uia /fo csv | ConvertFrom-Csv).Status -eq "Running"); [Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-Content -Encoding UTF8 C:\src\uia.txt'
  ;;
clip)
: "${2:?text T, html, bitmap, png, files or dump}"
  shift
  # As uia: the script and its step in files, run on the desktop (whose
  # clipboard it is), waited for; then what it read.
  ssh_to '[IO.File]::WriteAllText("C:\src\clip.ps1", [Console]::In.ReadToEnd())' <"$root/testkit/vm/windows/clip.ps1"
  printf '%s\r\n' "$*" | ssh_to '[Console]::InputEncoding = [Text.Encoding]::UTF8; [IO.File]::WriteAllText("C:\src\clip-args.txt", [Console]::In.ReadToEnd())'
  ssh_to 'Remove-Item -ErrorAction SilentlyContinue C:\src\clip.txt; schtasks /create /f /tn waymore-clip /sc once /st 23:59 /it /ru waymore /tr "powershell -STA -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File C:\src\clip.ps1" | Out-Null; schtasks /run /tn waymore-clip | Out-Null; do { Start-Sleep -Milliseconds 300 } while ((schtasks /query /tn waymore-clip /fo csv | ConvertFrom-Csv).Status -eq "Running"); [Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-Content -Encoding UTF8 C:\src\clip.txt'
  ;;
drag)
  if [ "${2:-}" = log ]; then
    ssh_to '[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-Content -Encoding UTF8 C:\src\drag.txt'
    exit
  fi
  # On the desktop (an STA thread, as OLE's drags want), left running.
  ssh_to '[IO.File]::WriteAllText("C:\src\drag.ps1", [Console]::In.ReadToEnd())' <"$root/testkit/vm/windows/drag.ps1"
  ssh_to 'Remove-Item -ErrorAction SilentlyContinue C:\src\drag.txt; schtasks /create /f /tn waymore-drag /sc once /st 23:59 /it /ru waymore /tr "powershell -STA -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File C:\src\drag.ps1" | Out-Null; schtasks /run /tn waymore-drag | Out-Null; while (-not (Test-Path C:\src\drag.txt)) { Start-Sleep -Milliseconds 300 }'
  ;;
shot)
  out=${2:?a PNG file to write}
  # QEMU's own picture of the display (its monitor), as PPM, then PNG.
  "$engine" exec "$name" sh -c 'printf "screendump /dev/shm/shot.ppm\n" | nc -q 1 -U /dev/shm/monitor.sock >/dev/null; cat /dev/shm/shot.ppm' |
    python3 -c '
import struct, sys, zlib
d = sys.stdin.buffer.read()
magic, size, depth, px = d.split(b"\n", 3)
w, h = map(int, size.split())
rows = b"".join(b"\0" + px[y * w * 3:(y + 1) * w * 3] for y in range(h))
chunk = lambda t, b: struct.pack(">I", len(b)) + t + b + struct.pack(">I", zlib.crc32(t + b))
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")
open(sys.argv[1], "wb").write(png)
' "$out"
  ;;
session)
  shift
  codec=auto
  if [ "${1:-}" = --codec ]; then codec=$2; shift 2; fi
  # The GPU's render node, for the host's VA-API encoder (lossy windows).
  gpu=""
  [ -e /dev/dri/renderD128 ] && gpu="--device /dev/dri/renderD128"
  # Arch's libraries, as the workspace was built against (this machine's).
  "$engine" rm -f "$name-session" >/dev/null 2>&1 || true
  # shellcheck disable=SC2086
  "$engine" run -d --name "$name-session" --network "container:$name" $gpu \
    -v "$root/target/debug:/pw:ro" -v "$root/testkit/vm/windows/session.sh:/session.sh:ro" \
    docker.io/library/archlinux:latest sleep infinity >/dev/null
  "$engine" exec "$name-session" sh -c 'pacman -Sy --noconfirm --needed ffmpeg opus libdrm libva mesa systemd-libs >/dev/null 2>&1 && useradd -m session'
  "$engine" exec -d -u session -e "PW_CODEC=$codec" "$name-session" sh /session.sh "$@"
  fp=""
  while [ -z "$fp" ]; do
    sleep 0.5
    if "$engine" exec "$name-session" grep -q "the host stopped" /home/session/host.log 2>/dev/null; then
      "$engine" exec "$name-session" cat /home/session/host.log >&2
      exit 1
    fi
    fp=$("$engine" exec "$name-session" cat /home/session/host.log 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | sed -n 's/.*host ready.* fingerprint=\([0-9a-f-]*\).*/\1/p')
  done
  echo "windows-vm: a session at 172.30.0.1:4434; in the VM:"
  echo "  pw-viewer-windows --connect 172.30.0.1:4434 --fingerprint $fp"
  ;;
session-log)
  "$engine" exec "$name-session" cat "/home/session/${2:-host}.log"
  ;;
unsession)
  "$engine" rm -f "$name-session" >/dev/null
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
