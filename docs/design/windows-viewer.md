# The Windows viewer

Stage 4's Windows viewer: `pw-viewer-windows` (`viewers/reference-windows`),
each remote window a native window on the Windows desktop, or (`--desktop`)
the whole session as one full-screen desktop. Like the Linux viewer it is a
composition root only, on the public viewer SDK: the viewer shell, QUIC, and
the desktop window adapter's winit backend (`adapters/desktop-window`), which
the Linux viewer uses on X11 and is now built for Windows too. What differs
is what Windows has and what it lacks.

## What it is built from

| | Linux viewer | Windows viewer |
|---|---|---|
| windows | Wayland (sctk) or winit on X11 | winit (Win32), drawn by softbuffer |
| lossless pictures | zstd (C) | ruzstd (pure Rust, as the web page) |
| lossy pictures | FFmpeg's H.264 | none yet: the Hello says no lossy frames, so the host keeps its windows lossless |
| audio | libopus | opus-pure, played and recorded through cpal (WASAPI) |
| reaching the host | QUIC, or its Unix socket | QUIC |
| the device's certificate | `~/.config/post-wayland` | `%APPDATA%\post-wayland` |
| light or dark | the settings portal | Windows', through winit (`ThemeChanged`) |
| notifications | the desktop's service | wait at the host (toasts: not yet) |

The adapter's Linux-only parts (the Wayland backend, the X11 window manager
and clipboard, D-Bus) are compiled only on Linux and the BSDs; CI's portable
job builds and tests the adapter and the viewer on Windows and macOS.

## Windows' own behaviour

- **Popups and dialogs are owned windows** (`with_owner_window`): kept above
  the window they belong to, minimised with it, and off the taskbar.
  Tooltips (popups without a grab) are shown without taking the keys.
- **The clipboard**, text both ways (`windows_clipboard.rs`, on
  clipboard-win). A listener (`AddClipboardFormatListener`, on a thread of
  its own) hears every change; a change with text is offered to the host as
  `text/plain;charset=utf-8`, and the host's reads are answered from the
  clipboard as it is then. Changes within 30 ms are one: a program's copy
  may change it a format at a time, and each was offered. The session's
  text is read from the host as soon as it's offered and put on Windows'
  clipboard, rather than rendered when something pastes: Windows' delayed
  rendering answers on a window's thread, which would wait on the network.
  The change this makes is known by the clipboard's sequence number and not
  offered back. Windows has no primary selection, and drags aren't carried
  yet.
- **The input method** (decision 23): windows allow the IME, its composition
  goes to the app as preedit and its result as a commit, and keys it uses
  are marked composing, typing nothing. This is the winit backend's, so X11
  gains it too. Not yet tried with a real CJK input method.
- **Text without a key**: Windows' `VK_PACKET` (typing tools, remote
  desktops sending Unicode) has no physical key; its text is committed on
  its own.
- **Fonts** for predictive echo: no fontconfig, so a generic family maps to
  Windows' fonts (monospace to Consolas, serif to Times New Roman, else
  Segoe UI). Apps' fonts are the session machine's, as in the browser.
- **Winsock**: our UDP socket is made with rustix, which (unlike std) needs
  Winsock started; a viewer whose first socket was ours failed with 10093.
  `pw_quic` starts it once.

## Testing it in a VM

`scripts/windows-vm.sh` runs Windows 11 Enterprise (evaluation) in KVM through
dockur/windows, listening only on this machine. Beside building and CI's
checks there, it drives the viewer end to end:

```sh
scripts/windows-vm.sh session examples/paint examples/clipboard   # a host and apps the VM reaches
scripts/windows-vm.sh cargo build --release -p pw-viewer-windows
scripts/windows-vm.sh desktop 'C:\src\waymore\target\release\pw-viewer-windows.exe --connect 172.30.0.1:4434 --fingerprint …'
scripts/windows-vm.sh input "move 300 300" "down" "move 500 400" "up" "text Hello" "copy some text"
scripts/windows-vm.sh shot screen.png
```

- **The session** runs in a container on the VM's own network (Docker's
  `--network container:`), at the VM's gateway address: nothing on this
  machine is opened, and its firewall (which drops containers' traffic to it)
  stays as it is. The host admits any device, since only the VM reaches it.
- **Programs on the VM's desktop** run as a scheduled task in the signed-in
  session (`/it`); an SSH session has no desktop.
- **Input** is Windows' own `SendInput` (`testkit/vm/windows/input.ps1`), as
  a user's mouse and keys come. QEMU's monitor can't place the pointer: its
  `mouse_move` is relative, went to the PS/2 mouse, and parked the pointer
  in the corner, where clicks show the desktop.
- **Screenshots** are QEMU's picture of the display, through its monitor.
- **The clock**: Windows reads QEMU's clock (UTC) as local time, and its
  default zone (Pacific) put it 8 hours ahead, so every build's outputs were
  newer than any source synced and nothing rebuilt. The VM's zone is UTC.

What was seen this way, at a 6.4 ms round trip: windows shown with
Windows' frames, drawing with the mouse, keys and typed text (accented and
symbols), the clipboard both ways (text with accents and ✓), the viewer
restarted and the session as it was, and desktop mode tiling two windows.

## Not yet

- Lossy pictures: Media Foundation's H.264 decoder (hardware where there
  is one) needs `unsafe` (COM), which this project allows only by name; or
  openh264's, in software, without.
- Windows' notifications (toasts), drag and drop, middle-click paste
  between session windows (decision 27's emulated primary selection).
- Screen readers: AccessKit serves the windows' trees through UI Automation
  as on the other platforms, but Narrator and NVDA haven't read them yet.
- The plan's checks: input mapping tables, clipboard round trips of rich
  text, images and files, the UX checklist (Alt-Tab, snapping, multiple
  monitors and scales), and latency on real hardware.
